# =============================================================================
#  finnCrop - one-click build
#
#  The version lives in Cargo.toml and nowhere else. tools\bump-version.ps1
#  moves it - only when something that goes into the exe has changed since the
#  last successful build - and this script builds at whatever it now says,
#  copying the result to dist\ under a name that says which build it is:
#
#      dist\finnCrop_v<version>.exe
#
#  finnCrop publishes two digits, so the last digit that moves is the minor one
#  (1.14 -> 1.15). Cargo itself insists on three parts, which is why Cargo.toml
#  reads "1.15.0" and the trailing part is always zero; build.rs trims it back
#  to "1.15" for the title bar, the About window and the version block.
#
#  Usage:
#    .\build.ps1                  release build, version bumped if sources changed
#    .\build.ps1 -Debug           debug build, never bumped
#    .\build.ps1 -KeepVersion     rebuild the current version unchanged
#    .\build.ps1 -Version 2.0     set the version outright (nothing is bumped)
#    .\build.ps1 -Clean           remove the build tree first
#
#  FFmpeg: ffmpeg.exe and ffprobe.exe from vendor\ are packed into the
#  executable. If they are not there yet they are downloaded once (about 110 MB)
#  from the one pinned gyan.dev package named below, and the download is checked
#  against that package's published SHA256 before anything uses it.
#
#  The pin matters twice over. GPL v3 asks for the source that corresponds to
#  the binary actually shipped, so the version cannot drift silently under a
#  document that names one version; and a fixed checksum is what makes "the
#  same build" mean something.
# =============================================================================

#  The -Debug switch is deliberately not [CmdletBinding()]: with that attribute
#  PowerShell adds its own common -Debug parameter and the two collide.

param(
    [switch] $Debug,
    [switch] $KeepVersion,
    [string] $Version,
    [switch] $Clean
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$vendorDir = Join-Path $root 'vendor'
$distDir = Join-Path $root 'dist'

# The FFmpeg build that is packed into every release, named exactly rather than
# left as "whatever is latest": the release notes and THIRD-PARTY.md point at the
# source for this version, and they would stop being true if this URL floated.
#
# The hash is the one gyan.dev publishes at
# https://www.gyan.dev/ffmpeg/builds/packages/ffmpeg-9.0.2-essentials_build.zip.sha256
$ffmpegVersion = '9.0.2'
$ffmpegUrl     = 'https://www.gyan.dev/ffmpeg/builds/packages/ffmpeg-9.0.2-essentials_build.zip'
$ffmpegSha256  = '60f467265b1e312373dbcd92200c2618a74850f98d3d078e94296bb3fa2047ba'

# --- the version, from the one place that holds it ---------------------------
#
# tools\bump-version.ps1 owns the number. It moves Cargo.toml only when the
# files that end up inside the exe changed since the last build, so a README
# edit does not consume a version and a rebuild of unchanged sources stays put.
# The stamp is written after the build succeeds: a failed build leaves the
# change visible to the next one.

$mode = 'auto'
if ($KeepVersion) { $mode = 'same' }
if ($Version) { $mode = 'set' }
# A debug build is not a release and must not consume a version. An explicit
# -Version still wins: that is a request, not a bump.
if ($Debug -and -not $Version) { $mode = 'same' }

$shortVersion = (& (Join-Path $root 'tools\bump-version.ps1') -Mode $mode -Version $Version | Out-String).Trim()
if (-not $shortVersion) { throw 'could not read the version' }

# --- FFmpeg, once -------------------------------------------------------------

function Get-VendorBinaries {
    $wanted = @('ffmpeg.exe', 'ffprobe.exe')
    $missing = $wanted | Where-Object { -not (Test-Path (Join-Path $vendorDir $_)) }
    if (-not $missing) { return }

    Write-Host ''
    Write-Host ("Downloading FFmpeg {0} once ({1})..." -f $ffmpegVersion, $ffmpegUrl)
    New-Item -ItemType Directory -Force -Path $vendorDir | Out-Null
    $zip = Join-Path $env:TEMP 'finnCrop-ffmpeg-essentials.zip'
    Invoke-WebRequest -Uri $ffmpegUrl -OutFile $zip -UseBasicParsing

    # The download is checked before it is unpacked: a substituted or truncated
    # archive must not end up inside a release.
    $actual = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
    if ($actual -ne $ffmpegSha256) {
        Add-Type -AssemblyName Microsoft.VisualBasic
        [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile($zip, 'OnlyErrorDialogs', 'SendToRecycleBin')
        throw "FFmpeg download failed its checksum.`n  expected $ffmpegSha256`n  got      $actual"
    }
    Write-Host ("  sha256 ok  {0}" -f $actual)

    $staging = Join-Path $env:TEMP 'finnCrop-ffmpeg-unpack'
    if (Test-Path $staging) {
        Add-Type -AssemblyName Microsoft.VisualBasic
        [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory($staging, 'OnlyErrorDialogs', 'SendToRecycleBin')
    }
    Expand-Archive -Path $zip -DestinationPath $staging -Force
    foreach ($name in $wanted) {
        $found = Get-ChildItem $staging -Recurse -Filter $name -File | Select-Object -First 1
        if (-not $found) { throw "$name is not in the archive from $ffmpegUrl" }
        Copy-Item $found.FullName (Join-Path $vendorDir $name) -Force
        Write-Host ("  vendor\{0}  {1:N1} MB" -f $name, ((Get-Item $found.FullName).Length / 1MB))
    }

    Add-Type -AssemblyName Microsoft.VisualBasic
    [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory($staging, 'OnlyErrorDialogs', 'SendToRecycleBin')
    [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile($zip, 'OnlyErrorDialogs', 'SendToRecycleBin')
}

Get-VendorBinaries

# --- build --------------------------------------------------------------------

$cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
if (-not (Test-Path $cargo)) { $cargo = 'cargo' }

if ($Clean) {
    $target = Join-Path $root 'target'
    if (Test-Path $target) {
        Write-Host 'Removing the previous build tree...'
        Add-Type -AssemblyName Microsoft.VisualBasic
        [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory($target, 'OnlyErrorDialogs', 'SendToRecycleBin')
    }
}

$profile = if ($Debug) { 'debug' } else { 'release' }
$exeName = "finnCrop_v$shortVersion.exe"
$built = Join-Path $root "target\$profile\finnCrop.exe"

Write-Host ''
Write-Host ("Building ({0})..." -f $profile)
$arguments = @('build')
if (-not $Debug) { $arguments += '--release' }
& $cargo @arguments
if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }

if (-not (Test-Path $built)) { throw "$built was not produced" }

New-Item -ItemType Directory -Force -Path $distDir | Out-Null
Copy-Item $built (Join-Path $distDir $exeName) -Force

# The sources in this build now have a version. Stamped only here, after the
# output exists, so a failed build leaves the change for the next one to bump.
& (Join-Path $root 'tools\bump-version.ps1') -Mode stamp | Out-Null

$out = Join-Path $distDir $exeName
Write-Host ''
Write-Host '==========================================================================='
Write-Host (" Build finished: version {0}, {1}" -f $shortVersion, $profile)
Write-Host '==========================================================================='
Write-Host (" {0}  ({1:N1} MB)" -f $out, ((Get-Item $out).Length / 1MB))
Write-Host ' FFmpeg and ffprobe are inside; on first run they are unpacked once to'
Write-Host ' %LOCALAPPDATA%\finnCrop\ffmpeg\<version>\.'
Write-Host '==========================================================================='
