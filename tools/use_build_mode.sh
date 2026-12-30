#!/bin/bash
# Переключить сборку ядра: `pe` (рабочая) или `elf` (задел WP-24).
# Шаблоны: config.pe.toml / config.elf.toml; активная — config.toml.
cd "$(dirname "$0")/../PureMind_Kernel/.cargo" || exit 1
cp -f config.toml "config.$( [ "$(grep -c '^target = "x86_64-unknown-none"' config.toml)" = 1 ] && echo elf || echo pe ).toml"
case "$1" in
  pe)  cp config.pe.toml config.toml ;;
  elf) cp config.elf.toml config.toml ;;
  *) echo "использование: $0 pe|elf"; exit 1 ;;
esac
echo "режим сборки: $1"
