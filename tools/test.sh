#!/bin/bash
# Полная проверка: сборка программы Ring 3 и ядра, затем все сценарии стенда
# в ДВУХ режимах загрузки — UEFI (прошивка OVMF) и BIOS (собственный
# загрузчик, WP-25). Код возврата ненулевой, если сборка или хотя бы один
# сценарий провалились.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/user"
cargo build --release
mkdir -p "$ROOT/PureMind_Kernel/user" "$ROOT/PureMind_Kernel/build"
cp target/x86_64-unknown-none/release/cortex_user "$ROOT/PureMind_Kernel/user/cortex_user.elf"
# Ядро собирается со встроенной копией обычной программы и магазином на
# диске (build.sh); только после этого — вариант программы с другой меткой
# (WP-26): сценарий `programs` записывает его на диск без пересборки ядра.
"$ROOT/tools/build.sh" >/dev/null
if ! PMOS_PROGRAM_TAG=updated cargo build --release; then
  echo "ИТОГ: не собрался вариант программы (PMOS_PROGRAM_TAG=updated)"
  exit 1
fi
cp target/x86_64-unknown-none/release/cortex_user "$ROOT/PureMind_Kernel/build/cortex_user_updated.elf"
cd "$ROOT"
fail=0
for boot in uefi bios; do
  for scenario in smoke ring3 memory learning neuron; do
    echo "=== [$boot] сценарий: $scenario"
    if ! python3 -I tools/harness.py --boot "$boot" --scenario "$scenario"; then
      fail=1
    fi
  done
done
# WP-26 — только для собственного загрузчика: магазин программ читается
# с системного диска; в UEFI-режиме диск загрузки — FAT, ядро берёт
# встроенную копию.
echo "=== [bios] сценарий: programs"
if ! python3 -I tools/harness.py --boot bios --scenario programs; then
  fail=1
fi
# Этап VIII «Обучение» — мир Коры тоже на системном диске.
echo "=== [bios] сценарий: conditioning"
if ! python3 -I tools/harness.py --boot bios --scenario conditioning; then
  fail=1
fi
if [ "$fail" -ne 0 ]; then
  echo "ИТОГ: ЕСТЬ ПРОВАЛЫ"
  exit 1
fi
echo "ИТОГ: все сценарии пройдены в обоих режимах загрузки"
