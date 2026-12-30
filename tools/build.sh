#!/bin/bash
# Сборка ядра в build/puremind_kernel.efi (Linux/macOS; на Windows — run.bat).
# Инструмент зафиксирован в PureMind_Kernel/rust-toolchain.toml.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/PureMind_Kernel"
if grep -q '^target = "x86_64-unknown-none"' .cargo/config.toml; then
  # ELF-режим (WP-24): ELF → PE конвертером, т.к. OVMF читает только PE.
  cargo build --release
  mkdir -p build
  cp target/x86_64-unknown-none/release/puremind_kernel build/puremind_kernel.elf
  python3 -I "$ROOT/tools/elf2efi.py" target/x86_64-unknown-none/release/puremind_kernel build/puremind_kernel.efi
  # Диск для BIOS-загрузки (WP-25): сектор 0 + stage2 + файл ядра;
  # в магазин программ (WP-26) кладётся образ Коры из user/cortex_user.elf.
  USER_ELF="$ROOT/PureMind_Kernel/user/cortex_user.elf"
  python3 -I "$ROOT/tools/mkdisk.py" "$ROOT/PureMind_Kernel/build/puremind_kernel.elf" \
      "$ROOT/PureMind_Kernel/build/disk.img" \
      $( [ -f "$USER_ELF" ] && echo "$USER_ELF" )
else
  # PE-режим: цель x86_64-unknown-uefi (MSVC ABI).
  cargo build --target x86_64-unknown-uefi "$@"
  mkdir -p build
  cp target/x86_64-unknown-uefi/debug/puremind_kernel.efi build/puremind_kernel.efi
fi
echo "OK: $ROOT/PureMind_Kernel/build/puremind_kernel.efi"
