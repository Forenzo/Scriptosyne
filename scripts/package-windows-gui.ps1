# Scriptosyne Windows Native Win32 Build & Packaging Script
# Requires Rust toolchain and either MSVC (cl.exe) or MinGW-w64 (gcc).
$ErrorActionPreference = "Stop"

$RootDir = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $RootDir

Write-Host "==> Building Rust release engine (scsc, scsr, scs)..."
cargo build --release --locked --offline

$DistDir = Join-Path $RootDir "dist\windows"
if (Test-Path $DistDir) { Remove-Item -Recurse -Force $DistDir }
New-Item -ItemType Directory -Force -Path $DistDir | Out-Null

$OutExe = Join-Path $DistDir "Scriptosyne.exe"
if (Get-Command cl -ErrorAction SilentlyContinue) {
    Write-Host "==> Compiling native Win32 frontend with MSVC..."
    cl /O2 /W3 /nologo gui\windows-win32\main.c user32.lib gdi32.lib comctl32.lib shell32.lib comdlg32.lib /Fe:$OutExe /link /SUBSYSTEM:WINDOWS
} elseif (Get-Command gcc -ErrorAction SilentlyContinue) {
    Write-Host "==> Compiling native Win32 frontend with MinGW-w64..."
    gcc -O2 -Os -s -mwindows gui/windows-win32/main.c -lcomctl32 -lshell32 -lcomdlg32 -lgdi32 -o $OutExe
} else {
    throw "Neither MSVC (cl.exe) nor MinGW-w64 (gcc) found on PATH."
}

Copy-Item target\release\scs.exe $DistDir
Copy-Item target\release\scsr.exe $DistDir
Copy-Item target\release\scsc.exe $DistDir
Copy-Item gui\windows-win32\register-scs.reg $DistDir
Copy-Item assets\logo.svg $DistDir

$GuiSize = (Get-Item $OutExe).Length
Write-Host ""
Write-Host "==> Packaged Windows distribution in $DistDir"
Write-Host "Frontend executable size: $GuiSize bytes"
Write-Host "Optional Explorer mounting: install WinFsp (https://winfsp.dev) and mount via scs."
