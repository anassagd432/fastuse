# fastuse installer & lifecycle manager (Windows 10/11, no admin needed)
#
#   irm https://github.com/anassagd432/fastuse/releases/latest/download/install.ps1 | iex
#
# Lifecycle capabilities:
#   - Install / Update: Downloads release zip + verifies SHA256 (or installs -LocalBinary offline),
#     backs up running fastuse.exe -> fastuse.exe.old, updates User PATH, unpacks browser extension,
#     registers native messaging host, configures MCP clients, and optionally sets UI permission mode.
#   - Repair (-Repair): Re-unpacks extension, re-registers native messaging host, re-runs setup & doctor.
#   - Rollback (-Rollback): Atomically restores fastuse.exe.old -> fastuse.exe and verifies health.
#   - Uninstall (-Uninstall [-PurgeData]): Unregisters browser native host, removes User PATH entry,
#     removes installed binary, and preserves user data unless -PurgeData is passed.

param(
    [string]$Repo = $(if ($env:FASTUSE_REPO) { $env:FASTUSE_REPO } else { "anassagd432/fastuse" }),
    [string]$Version = $(if ($env:FASTUSE_VERSION) { $env:FASTUSE_VERSION } else { "latest" }),
    [string]$InstallDir = $(if ($env:FASTUSE_INSTALL_DIR) { $env:FASTUSE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\fastuse" }),
    [string]$LocalBinary = "",
    [ValidateSet("", "ask_each_session", "always_allow_ui")]
    [string]$PermissionMode = "",
    [switch]$NoAgy,
    [switch]$SkipPath,
    [switch]$SkipBrowserHost,
    [switch]$Repair,
    [switch]$Rollback,
    [switch]$Uninstall,
    [switch]$PurgeData
)

$ErrorActionPreference = "Stop"

function Get-DetectedChromiumBrowsers {
    $candidates = @(
        @{ Name = "Brave"; Path = "$env:ProgramFiles\BraveSoftware\Brave-Browser\Application\brave.exe" },
        @{ Name = "Brave (User)"; Path = "$env:LOCALAPPDATA\BraveSoftware\Brave-Browser\Application\brave.exe" },
        @{ Name = "Chrome"; Path = "$env:ProgramFiles\Google\Chrome\Application\chrome.exe" },
        @{ Name = "Chrome (User)"; Path = "$env:LOCALAPPDATA\Google\Chrome\Application\chrome.exe" },
        @{ Name = "Edge"; Path = "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe" },
        @{ Name = "Edge (x64)"; Path = "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe" },
        @{ Name = "Vivaldi"; Path = "$env:LOCALAPPDATA\Vivaldi\Application\vivaldi.exe" }
    )
    $found = @()
    foreach ($c in $candidates) {
        if ($c.Path -and (Test-Path $c.Path)) {
            $found += $c.Name
        }
    }
    return $found
}

function Add-UserPathEntry([string]$TargetDir) {
    if ($SkipPath) { return }
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $segments = @()
    if ($userPath) { $segments = $userPath -split ";" | Where-Object { $_ -ne "" } }
    if ($segments -notcontains $TargetDir) {
        $newPath = (@($TargetDir) + $segments) -join ";"
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "==> added $TargetDir to User PATH"
    }
    if (($env:Path -split ";") -notcontains $TargetDir) {
        $env:Path = "$TargetDir;$env:Path"
    }
}

function Remove-UserPathEntry([string]$TargetDir) {
    if ($SkipPath) { return }
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not $userPath) { return }
    $segments = $userPath -split ";" | Where-Object { $_ -ne "" -and $_.TrimEnd('\') -ne $TargetDir.TrimEnd('\') }
    [Environment]::SetEnvironmentVariable("Path", ($segments -join ";"), "User")
}

$arch = $env:PROCESSOR_ARCHITECTURE
if ($arch -notin @("AMD64", "ARM64")) {
    throw "Unsupported Windows processor architecture: '$arch' (requires AMD64 or ARM64)."
}

$dir = $InstallDir
$exe = Join-Path $dir "fastuse.exe"
$exeOld = "$exe.old"

if ($Uninstall) {
    Write-Host "==> uninstalling fastuse from $dir"
    if ((Test-Path $exe) -and (-not $SkipBrowserHost)) {
        try { & $exe browser-uninstall | Out-Host } catch { Write-Warning "browser-uninstall warning: $_" }
    }
    Remove-UserPathEntry -TargetDir $dir
    if (Test-Path $dir) {
        Remove-Item -Path $dir -Recurse -Force -ErrorAction SilentlyContinue
    }
    $dataDir = if ($env:FASTUSE_DATA_DIR) { $env:FASTUSE_DATA_DIR } else { Join-Path $env:LOCALAPPDATA "fastuse" }
    if ($PurgeData -and (Test-Path $dataDir)) {
        Remove-Item -Path $dataDir -Recurse -Force -ErrorAction SilentlyContinue
        Write-Host "==> purged data directory $dataDir"
    } else {
        Write-Host "==> preserved local data directory ($dataDir); pass -PurgeData to remove"
    }
    Write-Host "==> uninstall complete"
    return
}

if ($Rollback) {
    if (-not (Test-Path $exeOld)) {
        throw "No previous backup found at $exeOld to roll back to."
    }
    Write-Host "==> rolling back $exe from $exeOld"
    $tmpSwap = "$exe.rollback_swap"
    if (Test-Path $tmpSwap) { Remove-Item $tmpSwap -Force -ErrorAction SilentlyContinue }
    if (Test-Path $exe) { Move-Item -Path $exe -Destination $tmpSwap -Force }
    Move-Item -Path $exeOld -Destination $exe -Force
    if (Test-Path $tmpSwap) { Remove-Item $tmpSwap -Force -ErrorAction SilentlyContinue }
    & $exe --version | Out-Host
    Write-Host "==> rollback verified"
    return
}

if ($Repair) {
    if (-not (Test-Path $exe)) {
        throw "fastuse is not installed at $exe. Run install.ps1 without -Repair first."
    }
    Write-Host "==> repairing fastuse installation at $exe"
    Add-UserPathEntry -TargetDir $dir
    if (-not $SkipBrowserHost) {
        & $exe browser-install | Out-Host
    } else {
        & $exe extension-path | Out-Host
    }
    if ((-not $SkipPath) -and (-not $SkipBrowserHost)) {
        $setupArgs = @("setup")
        if ($NoAgy) { $setupArgs += "--no-agy" }
        & $exe @setupArgs | Out-Host
    }
    if ($PermissionMode -ne "") {
        & $exe onboarding --mode $PermissionMode | Out-Host
    }
    $ErrorActionPreference = "Continue"
    & $exe doctor | Out-Host
    $global:LASTEXITCODE = 0
    Write-Host "==> repair complete"
    return
}

$browsers = Get-DetectedChromiumBrowsers
if ($browsers.Count -gt 0) {
    Write-Host ("==> detected Chromium browsers: " + ($browsers -join ", "))
} else {
    Write-Host "==> note: no standard Chromium browser path detected (desktop automation still active)"
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("fastuse-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force $tmp | Out-Null
$ProgressPreference = "SilentlyContinue"

try {
    $stage = Join-Path $tmp "x"
    New-Item -ItemType Directory -Force $stage | Out-Null

    if ($LocalBinary -ne "") {
        if (-not (Test-Path $LocalBinary)) {
            throw "LocalBinary not found at '$LocalBinary'"
        }
        Write-Host "==> staging local binary from $LocalBinary"
        Copy-Item -Path $LocalBinary -Destination (Join-Path $stage "fastuse.exe") -Force
    } else {
        $base = if ($Version -eq "latest") { "https://github.com/$Repo/releases/latest/download" } else { "https://github.com/$Repo/releases/download/$Version" }
        $zipName = "fastuse-windows-x86_64.zip"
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
        Expand-Archive (Join-Path $tmp $zipName) -DestinationPath $stage -Force
    }

    New-Item -ItemType Directory -Force $dir | Out-Null

    # Handle locked fastuse.exe on update by renaming the running binary aside before copying.
    if (Test-Path $exeOld) {
        Remove-Item $exeOld -Force -ErrorAction SilentlyContinue
    }
    if (Test-Path $exe) {
        $backup = if (Test-Path $exeOld) { "$exeOld." + [guid]::NewGuid().ToString("N").Substring(0, 8) } else { $exeOld }
        Move-Item -Path $exe -Destination $backup -Force
    }
    Copy-Item (Join-Path $stage "*") $dir -Recurse -Force

    Add-UserPathEntry -TargetDir $dir

    if (-not $SkipPath) {
        try {
            $smDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
            $lnk = Join-Path $smDir "FastUse.lnk"
            $ws = New-Object -ComObject WScript.Shell
            $sc = $ws.CreateShortcut($lnk)
            $sc.TargetPath = $exe
            $sc.Arguments = "setup-ui"
            $sc.WindowStyle = 7
            $sc.WorkingDirectory = $dir
            $sc.Description = "FastUse Setup, Microphone & Parallel Computer-Use Companion"
            $sc.Save()
            Write-Host "==> created Start Menu shortcut: $lnk"
        } catch {
            Write-Warning "Start Menu shortcut warning: $_"
        }
    }

    & $exe --version
    if ($PermissionMode -ne "") {
        & $exe onboarding --mode $PermissionMode | Out-Host
    }
    if ((-not $SkipPath) -and (-not $SkipBrowserHost)) {
        $setupArgs = @("setup")
        if ($NoAgy) { $setupArgs += "--no-agy" }
        & $exe @setupArgs | Out-Host
    } elseif (-not $SkipBrowserHost) {
        & $exe browser-install | Out-Host
    } else {
        & $exe extension-path | Out-Host
    }

    Write-Host ""
    Write-Host "Installed fastuse to: $exe"
    Write-Host ""
    Write-Host "Next steps:"
    Write-Host "  1. Configure UI permissions (once):       fastuse onboarding --mode always_allow_ui"
    Write-Host "  2. Launch floating Companion HUD:         fastuse companion"
    Write-Host "  3. Open a connected browser (if needed):  fastuse browser-open"
    Write-Host "  4. Verify health & hardware budget:       fastuse doctor; fastuse hardware"

    $ErrorActionPreference = "Continue"
    & $exe doctor | Out-Host
    $global:LASTEXITCODE = 0
}
finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
