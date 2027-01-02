# Staged portable installation only. No registration, elevation, network or PATH edits.
[CmdletBinding()]
param(
    [ValidateSet('Install','Repair','Update','Rollback','Uninstall')]
    [string]$Action='Install',
    [string]$Destination=(Join-Path $env:LOCALAPPDATA 'Programs\FastUse-Preview')
)
$ErrorActionPreference='Stop'
$root=[IO.Path]::GetFullPath($Destination)
$exe=Join-Path $root 'fastuse.exe'
$previous=Join-Path $root 'fastuse.previous.exe'
$marker=Join-Path $root '.fastuse-preview'
$link=Join-Path $root 'FastUse.lnk'
$source=Join-Path $PSScriptRoot 'fastuse.exe'
$identity='FastUse Windows preview 1'
if (Test-Path -LiteralPath $root) {
    $dir=Get-Item -LiteralPath $root -Force
    if (-not $dir.PSIsContainer -or ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Use an ordinary directory.'
    }
}
if ($Action -eq 'Install') {
    if (Test-Path -LiteralPath $root) { throw 'Choose a new directory. Existing installations are left intact.' }
} elseif (!(Test-Path -LiteralPath $marker -PathType Leaf) -or (Get-Content -LiteralPath $marker -Raw).Trim() -ne $identity) {
    throw 'This is not a FastUse preview installation.'
}
foreach ($path in @($exe,$previous,$link,$marker)) {
    if ((Test-Path -LiteralPath $path) -and ((Get-Item -LiteralPath $path -Force).Attributes -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Directory))) {
        throw "Unexpected directory or link $path"
    }
}
if ($Action -eq 'Uninstall') {
    foreach ($path in @($exe,$previous,$link,$marker)) {
        if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force }
    }
    if (!(Get-ChildItem -LiteralPath $root -Force)) { [IO.Directory]::Delete($root,$false) }
    Write-Output 'Preview removed. Preferences and unrelated files have been retained.'
    return
}
if ($Action -eq 'Rollback') {
    if (!(Test-Path -LiteralPath $previous -PathType Leaf)) { throw 'No previous build in this preview.' }
    [IO.File]::Replace($previous,$exe,[System.Management.Automation.Language.NullString]::Value)
} else {
    $expected=(Get-Content -LiteralPath (Join-Path $PSScriptRoot 'fastuse.sha256') -Raw).Trim()
    if ($expected -notmatch '^[0-9a-f]{64}$' -or (Get-FileHash -LiteralPath $source).Hash -ne $expected) {
        throw 'Package integrity check failed.'
    }
    if ($Action -eq 'Install') {
        New-Item -ItemType Directory -Path $root | Out-Null
        [IO.File]::WriteAllText($marker,$identity)
    }
    $temp=Join-Path $root ([IO.Path]::GetRandomFileName())
    try {
        [IO.File]::Copy($source,$temp,$false)
        if ((Get-FileHash -LiteralPath $temp).Hash -ne $expected) { throw 'Copy verification failed.' }
        if (Test-Path -LiteralPath $exe) {
            if ($Action -eq 'Update') { [IO.File]::Replace($temp,$exe,$previous) }
            else { [IO.File]::Replace($temp,$exe,[System.Management.Automation.Language.NullString]::Value) }
        } else { [IO.File]::Move($temp,$exe) }
    } finally {
        if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp }
    }
}
$shell=New-Object -ComObject WScript.Shell
$shortcut=$shell.CreateShortcut($link)
$shortcut.TargetPath=$exe
$shortcut.Arguments='companion'
$shortcut.WorkingDirectory=$root
$shortcut.WindowStyle=7
$shortcut.IconLocation="$exe,0"
$shortcut.Save()
Write-Output "FastUse preview $Action complete. Launch $link"
