# Shared local verification output boundary (PowerShell 7).
# Only -VerboseLog replays raw command output. The core owns verification.
[CmdletBinding()]
param([switch]$Plan, [switch]$Full, [string]$Only, [switch]$VerboseLog)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$core = Join-Path $PSScriptRoot 'check-core.ps1'
$hostExe = Join-Path $PSHOME 'pwsh.exe'
if (!(Test-Path -LiteralPath $hostExe)) { $hostExe = Join-Path $PSHOME 'pwsh' }
$argv = [Collections.Generic.List[string]]::new()
foreach ($a in @('-NoProfile','-NonInteractive','-File',$core)) { $argv.Add($a) }
foreach ($entry in $PSBoundParameters.GetEnumerator()) {
    if ($entry.Key -eq 'VerboseLog') { continue }
    if ($entry.Value -is [Management.Automation.SwitchParameter]) {
        if ($entry.Value.IsPresent) { $argv.Add("-$($entry.Key)") }
    } else {
        $argv.Add("-$($entry.Key)")
        $argv.Add([string]$entry.Value)
    }
}
if ($Plan) { & $hostExe @argv; exit $LASTEXITCODE }

function Clip-Line([string]$Text,[int]$Max=240) {
    if (!$Text) { return '' }
    $s = [regex]::Replace($Text, '\x1B\[[0-?]*[ -/]*[@-~]', '').Trim().Replace($root,'<repo>')
    if ($s.Length -gt $Max) { return $s.Substring(0,$Max-3)+'...' }
    return $s
}
function Add-Recent($List,[string]$Text,[int]$Max) {
    if (!$Text -or $List.Contains($Text)) { return }
    $List.Add($Text)
    while ($List.Count -gt $Max) { $List.RemoveAt(0) }
}
function Read-Log([string]$File) {
    $tail=[Collections.Generic.List[string]]::new()
    $errors=[Collections.Generic.List[string]]::new()
    $tests=[Collections.Generic.List[string]]::new()
    if (Test-Path -LiteralPath $File -PathType Leaf) {
        $reader=[IO.StreamReader]::new($File,[Text.Encoding]::UTF8,$true)
        try {
            while ($null -ne ($raw=$reader.ReadLine())) {
                if ($raw -eq '[LOCAL_CHECK_STEP_START]') {
                    $tail.Clear(); $errors.Clear()
                    continue
                }
                $line=Clip-Line $raw 280
                Add-Recent $tail $line 7
                # These patterns summarize display only; they never decide pass/fail.
                if ($line -match '(?i)^(?:=+\s*)?\d+\s+(?:passed|failed|skipped|deselected|errors?)\b|^Ran \d+ tests? in\b|^OK(?:\s*\(.*\))?$|^FAILED\s*\(|^(?:Test Files|Tests|Test Suites|Snapshots):?\s+\d+|^test result:|^(?:ℹ\s*)?(?:tests|pass|fail|skipped|todo)\s+\d+$|^Mobile Product Contract:|^\[dependency-closure\]') {
                    Add-Recent $tests $line 10
                }
                if ($line -match '(?i)^(?:E\s+|FAILED\b|FAIL\b|ERROR\b|FATAL\b|Exception\b|Traceback\b|[A-Za-z.]*Error:|npm\s+(?:ERR!|error)\b|CHECK_RUNNER_(?:ERROR|FAILURE)\b|error(?:\[[A-Z0-9]+\])?:)|:\d+(?::\d+)?:?\s+error\b') {
                    Add-Recent $errors $line 7
                }
            }
        } finally { $reader.Dispose() }
    }
    return [pscustomobject]@{Tail=@($tail);Errors=@($errors);Tests=@($tests)}
}
$logBase=Join-Path $root '.local/logs/local-check'
$cursor=$root
foreach ($part in ([IO.Path]::GetRelativePath($root,$logBase) -split '[\\/]')) {
    $cursor=Join-Path $cursor $part
    $item=Get-Item -LiteralPath $cursor -Force -ErrorAction SilentlyContinue
    if ($item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw "Linked log path: $cursor" }
}
New-Item -ItemType Directory -Path $logBase -Force | Out-Null
$runId='run-'+[DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ')+'-'+[guid]::NewGuid().ToString('N')
$runDir=Join-Path $logBase $runId
New-Item -ItemType Directory -Path $runDir | Out-Null
$outPath=Join-Path $runDir 'stdout.log'
$errPath=Join-Path $runDir 'stderr.log'
$eventPath=Join-Path $runDir 'steps.jsonl'
$timer=[Diagnostics.Stopwatch]::StartNew()
$code=1
$runnerError=''
$proc=$null; $outFile=$null; $errFile=$null; $started=$false
try {
    $outFile=[IO.File]::Open($outPath,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::Read)
    $errFile=[IO.File]::Open($errPath,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::Read)
    $info=[Diagnostics.ProcessStartInfo]::new()
    $info.FileName=$hostExe
    $info.WorkingDirectory=(Get-Location).ProviderPath
    $info.UseShellExecute=$false
    $info.RedirectStandardOutput=$true
    $info.RedirectStandardError=$true
    $info.CreateNoWindow=$true
    foreach ($a in $argv) { $info.ArgumentList.Add($a) }
    $info.Environment['LOCAL_CHECK_EVENT_FILE']=$eventPath
    $info.Environment['LOCAL_CHECK_LOG_DIR']=$runDir
    $proc=[Diagnostics.Process]::new()
    $proc.StartInfo=$info
    if (!$proc.Start()) { throw 'Could not start local verification' }
    $started=$true
    $copyOut=$proc.StandardOutput.BaseStream.CopyToAsync($outFile)
    $copyErr=$proc.StandardError.BaseStream.CopyToAsync($errFile)
    $proc.WaitForExit()
    $copyOut.GetAwaiter().GetResult() | Out-Null
    $copyErr.GetAwaiter().GetResult() | Out-Null
    $code=$proc.ExitCode
} catch {
    $runnerError=Clip-Line $_.Exception.Message 500
} finally {
    if ($started -and !$proc.HasExited) {
        try { $proc.Kill($true); $proc.WaitForExit() } catch { $runnerError='Owned process cleanup failed'; $code=1 }
    }
    if ($outFile) { $outFile.Dispose() }
    if ($errFile) { $errFile.Dispose() }
    if ($proc) { $proc.Dispose() }
    $timer.Stop()
}
$events=@()
if (Test-Path -LiteralPath $eventPath -PathType Leaf) {
    foreach ($line in [IO.File]::ReadLines($eventPath,[Text.Encoding]::UTF8)) {
        try { $events+=($line | ConvertFrom-Json -ErrorAction Stop) } catch {}
    }
}
$starts=@($events | Where-Object state -eq 'start')
$passes=@($events | Where-Object state -eq 'pass')
$failed=@($events | Where-Object state -eq 'fail')
$outInfo=Read-Log $outPath
$errInfo=Read-Log $errPath
$nestedChecks=@()
$nested=Join-Path $runDir 'generation-studio/generation-studio.json'
if (Test-Path -LiteralPath $nested -PathType Leaf) {
    try { $nestedChecks=@((Get-Content -LiteralPath $nested -Raw | ConvertFrom-Json).checks) } catch {}
}
$result=if ($code -eq 0) { 'PASS' } else { 'FAIL' }
$elapsed=[Math]::Round($timer.Elapsed.TotalSeconds,2)
$receipt=[ordered]@{schema='local-check-output-v1';run_id=$runId;result=$result;exit_code=$code;duration_sec=$elapsed;steps_started=$starts.Count;steps_passed=$passes.Count;steps=$events;finished_utc=[DateTime]::UtcNow.ToString('o')}
$receipt | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $runDir 'result.json') -Encoding utf8
$displayPath=[IO.Path]::GetRelativePath($root,$runDir)
Write-Output "Result: $result (exit=$code, $($passes.Count)/$($starts.Count) steps, $($elapsed)s)"
Write-Output "Logs: $displayPath (stdout.log, stderr.log, result.json)"
$body=[Collections.Generic.List[string]]::new()
if ($code -eq 0) {
    $body.Add('Exit 0 covers executed commands only, not skipped/device/platform checks.')
    if ($nestedChecks.Count) { $body.Add("Generation Studio: $(@($nestedChecks | Where-Object status -eq 'PASS').Count)/$($nestedChecks.Count) checks passed") }
    $seen=@{}
    $summaries=[Collections.Generic.List[string]]::new()
    foreach ($line in @($outInfo.Tests)+@($errInfo.Tests)) {
        if (!$seen.ContainsKey($line)) { $seen[$line]=$true; $summaries.Add($line) }
    }
    $testText=$summaries -join [Environment]::NewLine
    if ($testText.Length -gt 530) { $testText=$testText.Substring(0,500)+'... (see result logs)' }
    if ($testText) { $body.Add($testText) }
    $labels=@($passes | Select-Object -First 10 | ForEach-Object { Clip-Line $_.label 80 })
    if ($labels.Count) {
        $labelText=$labels -join '; '
        if ($labelText.Length -gt 500) { $labelText=$labelText.Substring(0,470)+'... (see steps.jsonl)' }
        $body.Add('Checks: '+$labelText)
    }
    if ($passes.Count -gt 10) { $body.Add("Additional successful steps: $($passes.Count-10)") }
} else {
    if ($runnerError) { $body.Add("Runner: $runnerError") }
    if ($failed.Count) { $body.Add("Failed step: $(Clip-Line $failed[-1].label 160)") }
    elseif ($starts.Count -gt $passes.Count) { $body.Add("Unfinished step: $(Clip-Line $starts[-1].label 160)") }
    else { $body.Add('Failure outside a recorded step; see saved logs.') }
    foreach ($check in @($nestedChecks | Where-Object status -ne 'PASS' | Select-Object -First 3)) {
        $body.Add("Nested $($check.status): $(Clip-Line $check.label 100) - $(Clip-Line $check.detail 240)")
    }
    $seen=@{}
    foreach ($line in @($outInfo.Errors)+@($errInfo.Errors)+@($errInfo.Tail)+@($outInfo.Tail)) {
        if (!$seen.ContainsKey($line)) { $seen[$line]=$true; $body.Add($line) }
    }
    $body.Add('Read only the relevant saved log for further diagnosis.')
}
$text=$body -join [Environment]::NewLine
$budget=if ($code -eq 0) { 1150 } else { 4000 }
if ($text.Length -gt $budget) { $text=$text.Substring(0,$budget-42)+[Environment]::NewLine+'... more detail in saved logs.' }
if ($text) { Write-Output $text }
if ($VerboseLog) {
    Write-Output '--- stdout (full; explicit -VerboseLog) ---'
    Get-Content -LiteralPath $outPath
    Write-Output '--- stderr (full; explicit -VerboseLog) ---'
    Get-Content -LiteralPath $errPath
}
# Rotate only completed runs created by this runner; never touch active runs.
try {
    $completed=@(Get-ChildItem -LiteralPath $logBase -Directory -Force | Where-Object {
        $_.Name -match '^run-\d{8}T\d{9}Z-[0-9a-f]{32}$' -and -not ($_.Attributes -band [IO.FileAttributes]::ReparsePoint)
    } | ForEach-Object {
        $dir=$_
        $file=Get-Item -LiteralPath (Join-Path $dir.FullName 'result.json') -Force -ErrorAction SilentlyContinue
        if ($file -and $file.Length -lt 262144 -and -not ($file.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            try {
                $saved=Get-Content -LiteralPath $file.FullName -Raw | ConvertFrom-Json
                if ($saved.schema -eq 'local-check-output-v1' -and $saved.run_id -eq $dir.Name) {
                    [pscustomobject]@{Directory=$dir;Finished=$file.LastWriteTimeUtc}
                }
            } catch {}
        }
    } | Sort-Object Finished -Descending)
    foreach ($old in @($completed | Select-Object -Skip 3)) {
        if ($old.Directory.FullName -eq $runDir) { continue }
        if (Get-ChildItem -LiteralPath $old.Directory.FullName -Force -Recurse -Attributes ReparsePoint -ErrorAction SilentlyContinue | Select-Object -First 1) { continue }
        Remove-Item -LiteralPath $old.Directory.FullName -Recurse -Force
    }
} catch { Write-Output 'Warning: log retention cleanup incomplete; verification status unchanged.' }
exit $code
