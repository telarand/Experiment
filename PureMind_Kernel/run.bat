@echo off
set "LOG_FILE=qemu_output.log"

echo [0/4] Checking Rust version...
rustc --version | findstr "nightly"
if %errorlevel% neq 0 (
    echo ERROR: You must use the nightly channel of Rust.
    pause
    exit /b 1
)

echo [1/4] Building UEFI Kernel...
cargo build --target x86_64-unknown-uefi
if %errorlevel% neq 0 (
    echo Build failed!
    pause
    exit /b %errorlevel%
)

echo [2/4] Preparing UEFI Boot Directory...
set "BIN_PATH=%CD%\target\x86_64-unknown-uefi\debug\puremind_kernel.efi"
set "BOOT_DIR=%CD%\boot_dir"

if not exist "%BIN_PATH%" (
    echo ERROR: UEFI binary not found at %BIN_PATH%
    pause
    exit /b 1
)

if not exist "%BOOT_DIR%\EFI\BOOT" mkdir "%BOOT_DIR%\EFI\BOOT"
copy /Y "%BIN_PATH%" "%BOOT_DIR%\EFI\BOOT\BOOTX64.EFI"

echo [3/4] Locating UEFI Firmware (OVMF)...
set "OVMF_PATH=%CD%\OVMF.fd"
if not exist "%OVMF_PATH%" (
    if exist "C:\Program Files\qemu\OVMF.fd" set "OVMF_PATH=C:\Program Files\qemu\OVMF.fd"
)

if "%OVMF_PATH%"=="" (
    echo ERROR: OVMF.fd NOT FOUND. Please place it in the project folder.
    pause
    exit /b 1
)

echo [4/4] Launching QEMU...
:: Use absolute path for FAT drive to avoid "Could not read directory"
qemu-system-x86_64 -m 512M -bios "%OVMF_PATH%" -drive file=fat:rw:"%BOOT_DIR%",format=raw > %LOG_FILE% 2>&1

if %errorlevel% neq 0 (
    echo ERROR: QEMU exited with code %errorlevel%
    powershell -Command "Get-Content %LOG_FILE% -Tail 10"
    pause
    exit /b %errorlevel%
)

pause
