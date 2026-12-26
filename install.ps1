# fastuse installer (Windows, no admin needed)
#
#   irm https://github.com/anassagd432/fastuse/releases/latest/download/install.ps1 | iex
#
# Downloads the release zip, verifies its SHA256 against SHA256SUMS, installs to
# %LOCALAPPDATA%\Programs\fastuse, adds it to User PATH, registers the browser native host
# + extension, and runs `fastuse setup` (single source of truth for MCP configs, skills, and rules).

param(
    [string]$Repo = $(if ($env:FASTUSE_REPO) { $env:FASTUSE_REPO } else { "anassagd432/fastuse" }),
    [string]$Version = $(if ($env:FASTUSE_VERSION) { $env:FASTUSE_VERSION } else { "latest" }),
    [switch]$NoAgy
)

$ErrorActionPreference = "Stop"

$base = if ($Version -eq "latest") { "https://github.com/$Repo/releases/latest/download" } else { "https://github.com/$Repo/releases/download/$Version" }
$zipName = "fastuse-windows-x86_64.zip"
$dir = Join-Path $env:LOCALAPPDATA "Programs\fastuse"
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("fastuse-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force $tmp | Out-Null
$ProgressPreference = "SilentlyContinue"

try {
    Write-Host "==> downloading $zipName from $Repo ($Version)"
    Invoke-WebRequest "$base/$zipName" -OutFile (Join-Path $tmp $zipName) -UseBasicParsing
    Invoke-WebRequest "$base/SHA256SUMS" -OutFile (Join-Path $tmp "SHA256SUMS") -UseBasicParsing

    $want = $null
    foreach ($line in (Get-Content (Join-Path $tmp "SHA256SUMS"))) {
        $parts = $line.Trim() -split "\s+"
        if ($parts.Count -ge 2 -and $parts[1].TrimStart('*') -ceq $zipName) {
            $want = $parts[0]
            break
        }
    }
    $got = (Get-FileHash (Join-Path $tmp $zipName) -Algorithm SHA256).Hash
    if (-not $want -or $want -notmatch '^[0-9a-fA-F]{64}$' -or $want.ToLower() -ne $got.ToLower()) {
        throw "SHA256 mismatch for $zipName (expected '$want', got '$got'). Refusing to install."
    }
    Write-Host "==> checksum verified"

    $stage = Join-Path $tmp "x"
    Expand-Archive (Join-Path $tmp $zipName) -DestinationPath $stage -Force
    New-Item -ItemType Directory -Force $dir | Out-Null

    # Handle locked fastuse.exe on update by renaming the running binary aside before copying.
    $exe = Join-Path $dir "fastuse.exe"
    $exeOld = "$exe.old"
    if (Test-Path $exeOld) {
        Remove-Item $exeOld -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path $exe) {
        $backup = if (Test-Path $exeOld) { "$exeOld." + [guid]::NewGuid().ToString("N").Substring(0, 8) } else { $exeOld }
        Move-Item -Path $exe -Destination $backup -Force
    }
    Copy-Item (Join-Path $stage "*") $dir -Recurse -Force

    # Ensure %LOCALAPPDATA%\Programs\fastuse is on User PATH
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $segments = @()
    if ($userPath) { $segments = $userPath -split ";" | Where-Object { $_ -ne "" } }
    if ($segments -notcontains $dir) {
        $newPath = (@($dir) + $segments) -join ";"
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "==> added $dir to User PATH"
    }
    if (($env:Path -split ";") -notcontains $dir) {
        $env:Path = "$dir;$env:Path"
    }

    & $exe --version
    $setupArgs = @("setup")
    if ($NoAgy) { $setupArgs += "--no-agy" }
    & $exe @setupArgs | Out-Host

    Write-Host ""
    Write-Host "Installed fastuse to: $exe"
    Write-Host ""
    Write-Host "Next steps:"
    Write-Host "  1. Open a connected browser (if needed):  fastuse browser-open"
    Write-Host "  2. Verify health & local models:          fastuse doctor; fastuse models"

    $ErrorActionPreference = "Continue"
    & $exe doctor | Out-Host
    $global:LASTEXITCODE = 0
}
finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
