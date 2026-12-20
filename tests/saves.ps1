param([Parameter(Mandatory)][string]$Files)
$ErrorActionPreference = 'Stop'
$root = Get-Item -LiteralPath $Files
if (($root.Name -ne 'Files' -and $root.Parent.FullName -ne (Join-Path $root.PSDrive.Root 'SteamLibrary\steamapps\common')) -or [IO.DriveInfo]::new($root.PSDrive.Root).VolumeLabel -ne 'SteamFS') {
    throw 'Select the install directory of a mounted SteamFS game'
}
$work = Join-Path $root.FullName ([Guid]::NewGuid().ToString('N'))
$backup = "$work-backup"
[IO.Directory]::CreateDirectory($work) | Out-Null
try {
    $slot = Join-Path $work 'slot.dat'
    $tmp = Join-Path $work 'temp.dat'
    [IO.File]::WriteAllText($slot,'old')
    [IO.File]::WriteAllText($tmp,'new')
    [IO.File]::Replace($tmp,$slot,"$slot.bak")
    if ([IO.File]::ReadAllText("$slot.bak") -cne 'old') { throw 'Backup mismatch' }
    [IO.File]::SetAttributes($slot,[IO.FileAttributes]::Hidden)
    [IO.Directory]::Move($work,$backup)
    $moved = Join-Path $backup 'SLOT.DAT'
    if ([IO.File]::ReadAllText($moved) -cne 'new') { throw 'Save mismatch' }
    if (!([IO.File]::GetAttributes($moved) -band [IO.FileAttributes]::Hidden)) { throw 'Attribute lost' }
    'Save rotation passed'
} finally {
    foreach ($path in @($work,$backup)) {
        if ([IO.Directory]::Exists($path)) { [IO.Directory]::Delete($path,$true) }
    }
}
