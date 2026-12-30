#!/usr/bin/env python3
"""Собрать загрузочный диск для BIOS-загрузки Pure Mind OS (WP-25, WP-26).

Раскладка диска:
  LBA 0      — загрузочный сектор (boot.S, .boot)
  LBA 1..    — stage2 (boot.S, .stage2; 16/32/64-битный код загрузчика)
  LBA 64..   — файл ядра (ELF), только LOAD-часть
  LBA 2048.. — магазин программ Ring 3 (WP-26): заголовок `PMOSPROG` и
               слоты образов по 64 сектора; формат читает `programs.rs`.
Файл ядра не парсится здесь: загрузчик в 64-битном режиме разбирает ELF сам,
а mkdisk.py вписывает в stage2 только адрес `_bios_start` (из таблицы
символов ядра).

    python3 tools/mkdisk.py kernel.elf disk.img [program.elf ...]

Без программ магазин не пишется (ядро работает со встроенной копией).
"""
import struct
import subprocess
import sys
import zlib
from pathlib import Path

STAGE2_SECTORS = 32          # запас: stage2 помещается в 16 КиБ
KERNEL_LBA = 64
KERNEL_SECTORS = 1536        # LOAD-часть ядра ~660 КиБ + запас
DISK_SECTORS = KERNEL_LBA + KERNEL_SECTORS
PLACEHOLDER = 0xDEADBEEFDEADBEEF
PROGRAM_LBA = 2048           # магазин программ: 1 МиБ от начала диска
MAX_PROGRAMS = 4
SLOT_SECTORS = 64            # 32 КиБ на образ программы
STORE_MAGIC = b"PMOSPROG"


def assemble(root: Path) -> bytes:
    subprocess.run(["as", str(root / "tools" / "boot.S"),
                    "-o", "/tmp/pmos-boot.o"], check=True)
    subprocess.run(["ld", "-m", "elf_x86_64", "-T", str(root / "tools" / "boot.ld"),
                    "-o", "/tmp/pmos-boot.elf", "/tmp/pmos-boot.o"], check=True)
    subprocess.run(["objcopy", "-O", "binary", "/tmp/pmos-boot.elf",
                    "/tmp/pmos-boot.bin"], check=True)
    return Path("/tmp/pmos-boot.bin").read_bytes()


def bios_entry(kernel: Path) -> int:
    sym = subprocess.run(["nm", str(kernel)], capture_output=True, text=True, check=True).stdout
    for line in sym.splitlines():
        parts = line.split()
        if len(parts) == 3 and parts[2] == "_bios_start":
            return int(parts[0], 16)
    raise SystemExit("в ядре нет символа _bios_start — собрано не в ELF-режиме?")


def write_store(disk: bytearray, programs):
    """Записать магазин программ в образ диска (на месте, дописывая длину).

    `programs` — список пар (имя, байты образа). Формат (little-endian):
    сектор PROGRAM_LBA: magic | версия u32 | число записей u32 | записи по
    64 байт (имя[32], LBA u64, размер u32, CRC-32 u32, резерв); образ i —
    в слоте PROGRAM_LBA + 1 + i * SLOT_SECTORS. Читает `programs.rs`.
    """
    if len(programs) > MAX_PROGRAMS:
        raise SystemExit(f"магазин вмещает {MAX_PROGRAMS} программ, передано {len(programs)}")
    need = (PROGRAM_LBA + 1 + MAX_PROGRAMS * SLOT_SECTORS) * 512
    if len(disk) < need:
        disk.extend(bytes(need - len(disk)))
    header = bytearray(512)
    header[0:8] = STORE_MAGIC
    struct.pack_into("<II", header, 8, 1, len(programs))
    for i, (name, image) in enumerate(programs):
        if len(image) > SLOT_SECTORS * 512:
            raise SystemExit(f"образ {name!r} не влезает в слот {SLOT_SECTORS * 512} байт")
        lba = PROGRAM_LBA + 1 + i * SLOT_SECTORS
        e = 16 + i * 64
        header[e:e + 32] = name.encode()[:32].ljust(32, b"\0")
        struct.pack_into("<QII", header, e + 32, lba, len(image),
                         zlib.crc32(image) & 0xFFFFFFFF)
        off = lba * 512
        disk[off:off + len(image)] = image
    base = PROGRAM_LBA * 512
    disk[base:base + 512] = header


def main():
    if len(sys.argv) < 3:
        raise SystemExit(__doc__)
    root = Path(__file__).resolve().parent.parent
    blob = assemble(root)
    if blob[510:512] != b"\x55\xaa":
        raise SystemExit("сигнатуры 0x55AA нет в загрузочном секторе")
    # В blob stage2 начинается с LMA-смещения 0x400 (после сектора 0 и подкладки).
    stage2 = blob[1024:]
    if len(stage2) > STAGE2_SECTORS * 512:
        raise SystemExit(f"stage2 не влезает в {STAGE2_SECTORS} секторов: {len(stage2)}")

    entry = bios_entry(Path(sys.argv[1]))
    marker = struct.pack("<Q", PLACEHOLDER)
    off = stage2.find(marker)
    if off < 0:
        raise SystemExit("нет места для адреса _bios_start")
    stage2 = bytearray(stage2)
    struct.pack_into("<Q", stage2, off, entry)

    disk = bytearray(DISK_SECTORS * 512)
    disk[0:512] = blob[:512]
    # stage2 в blob идёт с LMA-смещения 0x400 (LBA 2): между сектором 0 и 0x8000.
    disk[1024:1024 + len(stage2)] = stage2
    kernel = Path(sys.argv[1]).read_bytes()
    # На диск кладётся только LOAD-часть файла (то, что читает загрузчик);
    # таблицы символов в LOAD не входят — и не должны докатываться до
    # магазина программ на LBA 2048.
    loads = []
    phoff = struct.unpack_from("<Q", kernel, 0x20)[0]
    phentsize = struct.unpack_from("<H", kernel, 0x36)[0]
    for i in range(struct.unpack_from("<H", kernel, 0x38)[0]):
        ph = phoff + i * phentsize
        if struct.unpack_from("<I", kernel, ph)[0] == 1:            # PT_LOAD
            off, filesz = struct.unpack_from("<QQ", kernel, ph + 8)[0], struct.unpack_from("<Q", kernel, ph + 32)[0]
            loads.append(off + filesz)
    needed = max(loads) if loads else 0
    if needed > KERNEL_SECTORS * 512:
        raise SystemExit(f"LOAD-часть ядра больше {KERNEL_SECTORS * 512 // 1024} КиБ: {needed}")
    kernel_lba_off = KERNEL_LBA * 512
    disk[kernel_lba_off:kernel_lba_off + needed] = kernel[:needed]

    programs = [(Path(p).stem, Path(p).read_bytes()) for p in sys.argv[3:]]
    if programs:
        write_store(disk, programs)
    Path(sys.argv[2]).write_bytes(disk)
    print(f"mkdisk: {sys.argv[2]} (stage2 {len(stage2)} байт, "
          f"ядро {needed} байт с LBA {KERNEL_LBA}, entry {entry:#x}, "
          f"программ в магазине: {len(programs)})")


if __name__ == "__main__":
    main()
