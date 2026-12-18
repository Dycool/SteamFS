# Run from an x64 Visual Studio developer shell with the C++ tools installed.
[CmdletBinding()]
param(
    [string] $Archive,
    [string] $SevenZip = "$env:ProgramFiles\7-Zip\7z.exe"
)

$ErrorActionPreference = 'Stop'
if ($env:VSCMD_ARG_TGT_ARCH -ne 'x64') {
    throw 'Run this script from an x64 Native Tools Command Prompt or Developer PowerShell for VS 2022.'
}
if (!(Test-Path -LiteralPath $SevenZip -PathType Leaf)) {
    throw 'Pass -SevenZip with the full path to 7z.exe.'
}
$SevenZip = (Resolve-Path -LiteralPath $SevenZip).Path
$work = Join-Path $PSScriptRoot 'obj\2606'
$out = Join-Path $PSScriptRoot 'bin'
New-Item -ItemType Directory -Force -Path $work, $out | Out-Null
if (!$Archive) {
    $Archive = Join-Path $work 'lzma2606.7z'
    if (!(Test-Path -LiteralPath $Archive)) {
        & curl.exe -fsSL 'https://github.com/ip7z/7zip/releases/download/26.06/lzma2606.7z' -o $Archive
        if ($LASTEXITCODE) { throw 'LZMA SDK download failed.' }
    }
}
$Archive = (Resolve-Path -LiteralPath $Archive).Path
$sha = [Security.Cryptography.SHA256]::Create()
try { $digest = [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($Archive))).Replace('-', '') }
finally { $sha.Dispose() }
if ($digest -ne '1d9da340870b12712e9068be178a4436fbad785486b62aed6e2aa88ea1e3bb65') {
    throw 'LZMA SDK archive hash mismatch.'
}

Push-Location $work
try {
    & $SevenZip x $Archive 'C\LzmaDec.c' 'C\*.h' 'Asm\x86\LzmaDecOpt.asm' 'Asm\x86\7zAsm.asm' -y
    if ($LASTEXITCODE) { throw 'SDK extraction failed.' }
    & ml64.exe /nologo /c /IAsm\x86 Asm\x86\LzmaDecOpt.asm
    if ($LASTEXITCODE) { throw 'Assembly failed.' }
    & cl.exe /nologo /O2 /MT /LD /DZ7_LZMA_DEC_OPT /IC "$PSScriptRoot\decode.c" C\LzmaDec.c LzmaDecOpt.obj /link /OUT:SteamFS.Lzma.dll
    if ($LASTEXITCODE) { throw 'Native build failed.' }
    Copy-Item -LiteralPath SteamFS.Lzma.dll -Destination $out -Force
}
finally { Pop-Location }
