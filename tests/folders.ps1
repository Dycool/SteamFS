# Enumerate real WinFsp directories without opening payload files or launching games.
param(
    [ValidatePattern('^[a-zA-Z]:$')][string]$Drive = 'S:',
    [ValidateRange(1,10)][int]$Passes = 2,
    [int]$MountProcess = 0,
    [string]$Csv
)
$ErrorActionPreference = 'Stop'
$root = [System.IO.DriveInfo]::new($Drive)
if ($root.VolumeLabel -ne 'SteamFS') { throw 'Expected a mounted SteamFS library' }
$games = @($root.RootDirectory.GetDirectories() | Where-Object { $_.Name -match '\[\d+\]$' } | Sort-Object Name)
if (!$games.Count) { throw 'No SteamFS game folders found' }
for ($pass = 1; $pass -le $Passes; $pass++) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $rows = foreach ($game in $games) {
        if ($MountProcess) {
            $process = Get-Process -Id $MountProcess
            if ($process.PrivateMemorySize64 -gt 3GB) { throw 'Stopped at 3 GiB of private memory' }
        }
        $app = [regex]::Match($game.Name,'\[(\d+)\]$').Groups[1].Value
        $count = 0
        $errorCode = 0
        $timer = [Diagnostics.Stopwatch]::StartNew()
        try {
            $files = [System.IO.DirectoryInfo]::new((Join-Path $game.FullName 'Files'))
            $count = $files.GetFileSystemInfos().Length
        } catch { $errorCode = $_.Exception.GetBaseException().HResult }
        $timer.Stop()
        [pscustomobject]@{Pass=$pass; AppId=$app; Entries=$count; ErrorCode=$errorCode; Ms=[math]::Round($timer.Elapsed.TotalMilliseconds,3)}
    }
    $clock.Stop()
    if ($Csv) { $rows | Export-Csv -LiteralPath $Csv -Append:($pass -gt 1) }
    $times = @($rows | Where-Object { !$_.ErrorCode -and $_.Entries } | Select-Object -ExpandProperty Ms | Sort-Object)
    [pscustomobject]@{
        Pass=$pass; Games=$games.Count; Listed=$times.Count
        Empty=@($rows | Where-Object { !$_.ErrorCode -and !$_.Entries }).Count
        Errors=@($rows | Where-Object ErrorCode -NE 0).Count
        Seconds=[math]::Round($clock.Elapsed.TotalSeconds,2)
        MedianMs=if ($times.Count) { $times[[math]::Floor(0.5 * ($times.Count - 1))] }
        P95Ms=if ($times.Count) { $times[[math]::Ceiling(0.95 * ($times.Count - 1))] }
        MaxMs=if ($times.Count) { $times[-1] }
        UsedBytes=$root.TotalSize - $root.TotalFreeSpace
        FreeBytes=$root.TotalFreeSpace
        PrivateMiB=if ($MountProcess) { [math]::Round($process.PrivateMemorySize64/1MB) }
    } | Format-List
}
