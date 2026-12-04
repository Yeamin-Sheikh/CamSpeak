<#
.SYNOPSIS
    Builds CamSpeak end to end:
    1. Windows 11 Virtual Camera COM DLL (`camspeak_vcam.dll`) and PC desktop app (`camspeak.exe`)
    2. Android Rust JNI library (`libcamspeak_jni.so`) across all 3 ABIs (arm64-v8a, armeabi-v7a, x86_64)
    3. Universal signed release Android APK (`dist/CamSpeak-Android-<version>.apk`)
    4. Windows 11 Inno Setup installer (`dist/CamSpeak-Setup-<version>.exe`)
    5. SHA-256 release checksums (`dist/checksums.json`) for GitHub Releases + Cloudflare Worker
#>
param(
    [string]$Version = "1.1.2"
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

Write-Host "[1/6] Running camspeak-core unit tests..."
cargo test -p camspeak-core
if ($LASTEXITCODE -ne 0) { throw "camspeak-core unit tests failed with exit code $LASTEXITCODE" }

Write-Host "[2/6] Building Windows Virtual Camera COM DLL and PC app (release)..."
cargo build --release -p camspeak-vcam -p camspeak-pc
if ($LASTEXITCODE -ne 0) { throw "Windows release build failed with exit code $LASTEXITCODE" }

Write-Host "[3/6] Cross-compiling Rust Android JNI libraries (arm64-v8a, armeabi-v7a, x86_64)..."
$targets = @(
    @{ Triple = "aarch64-linux-android"; Abi = "arm64-v8a" },
    @{ Triple = "armv7-linux-androideabi"; Abi = "armeabi-v7a" },
    @{ Triple = "x86_64-linux-android"; Abi = "x86_64" }
)
foreach ($t in $targets) {
    cargo build --release -p camspeak-android-jni --target $t.Triple
    if ($LASTEXITCODE -ne 0) { throw "Android JNI build failed for $($t.Triple) with exit code $LASTEXITCODE" }
    $jniDir = Join-Path $root "android\app\src\main\jniLibs\$($t.Abi)"
    New-Item -ItemType Directory -Force -Path $jniDir | Out-Null
    Copy-Item -Force (Join-Path $root "target\$($t.Triple)\release\libcamspeak_jni.so") (Join-Path $jniDir "libcamspeak_jni.so")
}

Write-Host "[4/6] Building universal release Android APK..."
$builtApk = Join-Path $root "android\app\build\outputs\apk\release\app-release.apk"
if (Test-Path $builtApk) { Remove-Item -Force $builtApk }
Push-Location (Join-Path $root "android")
if (-not $env:JAVA_HOME) {
    $jdkCandidates = Get-ChildItem -Path (Join-Path $env:LOCALAPPDATA "Android\jdk") -Directory -ErrorAction SilentlyContinue | Sort-Object Name -Descending
    if ($jdkCandidates) { $env:JAVA_HOME = $jdkCandidates[0].FullName }
}
$env:GRADLE_OPTS = "-Xmx1536m -XX:MaxMetaspaceSize=512m -Dfile.encoding=UTF-8"
.\gradlew.bat assembleRelease --no-daemon
$gradleExit = $LASTEXITCODE
Pop-Location
if ($gradleExit -ne 0) { throw "Android Gradle assembleRelease failed with exit code $gradleExit" }
if (-not (Test-Path $builtApk)) { throw "Android APK was not produced at $builtApk" }

$distDir = Join-Path $root "dist"
New-Item -ItemType Directory -Force -Path $distDir | Out-Null
$apkOut = Join-Path $distDir "CamSpeak-Android-$Version.apk"
Copy-Item -Force $builtApk $apkOut

Write-Host "[5/6] Building Windows 11 installer with Inno Setup 6..."
$iscc = "C:\Program Files (x86)\Inno Setup 6\ISCC.exe"
if (-not (Test-Path $iscc)) {
    throw "Inno Setup 6 compiler not found at $iscc. Install Inno Setup 6 to build the Windows installer."
}
& $iscc "/DMyAppVersion=$Version" (Join-Path $root "installer\CamSpeak.iss")
if ($LASTEXITCODE -ne 0) { throw "Inno Setup compiler failed with exit code $LASTEXITCODE" }
$exeOut = Join-Path $distDir "CamSpeak-Setup-$Version.exe"

Write-Host "[6/6] Computing SHA-256 release checksums..."
$exeHash = (Get-FileHash -Algorithm SHA256 $exeOut).Hash.ToLower()
$apkHash = (Get-FileHash -Algorithm SHA256 $apkOut).Hash.ToLower()
$exeSize = (Get-Item $exeOut).Length
$apkSize = (Get-Item $apkOut).Length

$checksums = [ordered]@{
    version = $Version
    windows = [ordered]@{
        filename   = [System.IO.Path]::GetFileName($exeOut)
        sha256     = $exeHash
        size_bytes = $exeSize
    }
    android = [ordered]@{
        filename   = [System.IO.Path]::GetFileName($apkOut)
        sha256     = $apkHash
        size_bytes = $apkSize
    }
}
$checksumPath = Join-Path $distDir "checksums.json"
$checksums | ConvertTo-Json -Depth 4 | Set-Content -Path $checksumPath -Encoding UTF8

Write-Host ""
Write-Host "Release v$Version artifacts ready:"
Write-Host "  Windows Installer : $exeOut ($exeSize bytes) | SHA-256: $exeHash"
Write-Host "  Android APK       : $apkOut ($apkSize bytes) | SHA-256: $apkHash"
Write-Host "  Checksums JSON    : $checksumPath"
