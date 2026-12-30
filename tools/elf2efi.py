#!/usr/bin/env python3
"""ELF64 → PE32+ (EFI-приложение): чтобы OVMF загрузила ELF-ядро.

OVMF понимает только PE/COFF, поэтому ядро, собранное как ELF, перед
загрузкой превращается в PE. Каждый PT_LOAD-сегмент ELF становится секцией
PE; файловые смещения равны RVA (FileAlignment = SectionAlignment = 4 КиБ),
поэтому образ загружается «как есть». Ядро позиционно-независимо и не
содержит перемещений, поэтому таблица базовых перемещений не нужна.

    python3 tools/elf2efi.py kernel.elf kernel.efi
"""
import struct
import sys

PAGE = 0x1000
PT_LOAD = 1
PF_X = 1


def align_up(v, a):
    return (v + a - 1) // a * a


def read_elf(image):
    if image[:4] != b"\x7fELF" or image[4] != 2 or image[5] != 1:
        raise SystemExit("не ELF64 little-endian")
    e_machine, = struct.unpack_from("<H", image, 0x12)
    if e_machine != 62:
        raise SystemExit("не x86-64")
    entry, phoff = struct.unpack_from("<QQ", image, 0x18)
    phentsize, phnum = struct.unpack_from("<HH", image, 0x36)
    loads = []
    for i in range(phnum):
        p_type, p_flags, p_offset, p_vaddr, _pa, p_filesz, p_memsz = struct.unpack_from(
            "<IIQQQQQ", image, phoff + i * phentsize)
        if p_type == PT_LOAD:
            loads.append((p_flags, p_offset, p_vaddr, p_filesz, p_memsz))
    if not loads:
        raise SystemExit("нет PT_LOAD")
    return entry, loads


def size_of_headers_of(sections):
    return sections[0]["rva"]


def got_words(image):
    """Все непустые слова секций .got/.got.plt: при статической линковке
    `-no-pie` они заполнены абсолютными адресами, но записей перемещения
    для них нет — а прошивка обязана их поправить."""
    shoff, = struct.unpack_from("<Q", image, 0x28)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", image, 0x3A)
    str_off, = struct.unpack_from("<Q", image, shoff + shstrndx * shentsize + 24)
    base = min(v for _, _, v, _, _ in read_elf(image)[1])
    out = []
    for i in range(shnum):
        sh = shoff + i * shentsize
        sh_name, sh_type = struct.unpack_from("<II", image, sh)
        sh_addr, sh_offset, sh_size = struct.unpack_from("<QQQ", image, sh + 16)
        name = image[str_off + sh_name: image.index(b"\0", str_off + sh_name)].decode()
        if (name == ".got" or name == ".got.plt" or name.startswith(".data.rel.ro")) and sh_type == 1:
            for a in range(sh_addr, sh_addr + sh_size, 8):
                val, = struct.unpack_from("<Q", image, sh_offset + (a - sh_addr))
                if val:
                    out.append(a - base)
    return out


def absolute_relocs(image):
    """Смещения от базы образа для всех 64-битных абсолютных ссылок.
    Линковщик сохраняет их при `--emit-relocs` (секции .rela.*): записи
    R_X86_64_64 и R_X86_64_RELATIVE — то, что прошивка должна поправить при
    загрузке не по ImageBase. PC-относительные ссылки трогать нельзя."""
    shoff, = struct.unpack_from("<Q", image, 0x28)
    shentsize, shnum, shstrndx = struct.unpack_from("<HHH", image, 0x3A)
    str_off, = struct.unpack_from("<Q", image, shoff + shstrndx * shentsize + 24)
    base = min(v for _, _, v, _, _ in read_elf(image)[1])
    out = []
    for i in range(shnum):
        sh = shoff + i * shentsize
        sh_name, sh_type = struct.unpack_from("<II", image, sh)
        sh_offset, sh_size = struct.unpack_from("<QQ", image, sh + 24)
        if sh_type != 4:                                          # SHT_RELA
            continue
        for r in range(sh_offset, sh_offset + sh_size, 24):
            r_offset, r_info = struct.unpack_from("<QQ", image, r)
            if r_info & 0xFFFFFFFF in (1, 8):                     # R_X86_64_64, _RELATIVE
                out.append(r_offset - base)
    if not out:
        raise SystemExit("нет абсолютных перемещений: сборка без --emit-relocs?")
    return sorted(set(out) | set(got_words(image)))


def sections_rva(sections, off):
    """RVA смещения `off` от базы ELF: первый сегмент лежит с rva секции 0,
    все остальные выровнены относительно него так же, как в ELF."""
    return size_of_headers_of(sections) + off


def build_relocs(offsets, start_rva):
    """Таблица базовых перемещений PE: блоки по 4 КиБ, записи DIR64 (тип 10)."""
    blocks = {}
    for o in sorted(set(offsets)):
        blocks.setdefault(o // PAGE, []).append(o % PAGE)
    out = bytearray()
    for page in sorted(blocks):
        entries = [(10 << 12) | (o & 0xFFF) for o in blocks[page] if o % 4 == 0]
        entries = [e for e in entries]
        skipped = [o for o in blocks[page] if o % 4 != 0]
        if skipped:
            raise SystemExit(f"перемещение не кратно 4: {skipped[:3]}")
        if len(entries) % 2:
            entries.append(0)                                     # выравнивание блока
        size = 8 + 2 * len(entries)
        out += struct.pack("<II", page * PAGE, size)
        out += b"".join(struct.pack("<H", e) for e in entries)
    rva = align_up(start_rva, PAGE)
    return rva, len(out), bytes(out)


def build_pe(image):
    entry, loads = read_elf(image)
    base = min(v for _, _, v, _, _ in loads)
    n = len(loads) + 1          # + секция .reloc
    headers_size = 0x40 + 4 + 20 + 0xF0 + 40 * n
    size_of_headers = align_up(headers_size, PAGE)
    sections = []
    # Секции сохраняют взаимное расположение сегментов ELF (они выровнены
    # относительно базы), поэтому адреса в памяти = адреса линковки + сдвиг.
    cursor = size_of_headers
    for flags, off, vaddr, filesz, memsz in loads:
        rva = size_of_headers + (vaddr - base)
        raw = image[off:off + filesz]
        sections.append({
            "name": ".text" if flags & PF_X else ".data",
            "rva": rva, "raw": raw, "memsz": memsz,
            "chars": 0x60000020 if flags & PF_X else 0xC0000040,
        })
        # Следующая секция может начаться только после ПАМЯТИ сегмента
        # (memsz: файловые данные + .bss), а не после его сырых данных:
        # иначе .reloc ложится на начало .bss, и прошивка при загрузке
        # затирает ею первые статики ядра (DEBT №27).
        cursor = max(cursor, rva + align_up(memsz, PAGE))
    # Адреса линковки ELF обязаны совпасть с адресами в памяти: абсолютные
    # ссылки (GOT, указатели в данных) указывают на них. Поэтому база образа
    # PE ставится ниже базы ELF на RVA первого сегмента — секции лягут ровно
    # на свои ELF-адреса, а заголовки PE займут страницу перед ними.
    image_base = base - sections[0]["rva"]
    entry_rva = entry - image_base
    # Таблица перемещений: прошивка грузит образ не по ImageBase. Точные
    # адреса абсолютных ссылок берутся из ELF — линковщик сохраняет их при
    # `--emit-relocs` (записи R_X86_64_RELATIVE в секциях SHT_RELA).
    relocs = absolute_relocs(image)
    reloc_rva, reloc_size, reloc_raw = build_relocs(relocs, cursor)
    sections.append({"name": ".reloc", "rva": reloc_rva, "raw": reloc_raw, "memsz": len(reloc_raw),
                     "chars": 0x40000040})
    end = max(s["rva"] + align_up(s["memsz"], PAGE) for s in sections)
    out = bytearray()

    def put(data):
        out.extend(data)

    # DOS header + stub
    dos = bytearray(64)
    dos[0:2] = b"MZ"
    struct.pack_into("<I", dos, 0x3C, 0x40)
    put(dos)
    put(b"PE\0\0")
    put(struct.pack("<HHIIIHH", 0x8664, n, 0, 0, 0, 0xF0, 0x0222))
    end = max(s["rva"] + align_up(s["memsz"], PAGE) for s in sections)
    # Необязательный заголовок PE32+ (240 байт).
    opt = struct.pack("<HBB", 0x20B, 2, 1)                         # magic, версия линковщика
    opt += struct.pack("<III", len(sections[0]["raw"]), 0, 0)      # SizeOfCode, данные
    opt += struct.pack("<II", entry_rva, sections[0]["rva"])       # точка входа, база кода
    opt += struct.pack("<Q", image_base)                            # ImageBase
    opt += struct.pack("<II", PAGE, PAGE)                          # выравнивания секций и файла
    opt += struct.pack("<HHHHHH", 6, 0, 6, 0, 6, 0)                 # версии OS/образа/подсистемы
    opt += struct.pack("<III", 0, end, size_of_headers)            # Win32Version, SizeOfImage, SizeOfHeaders
    opt += struct.pack("<IHH", 0, 10, 0x0110)                      # CheckSum, Subsystem=EFI application, DllCharacteristics: NX_COMPAT|DYNAMIC_BASE
    opt += struct.pack("<QQQQ", PAGE, PAGE, PAGE, PAGE)            # стек/куча: EFI их не использует
    opt += struct.pack("<II", 0, 16)                               # LoaderFlags, NumberOfRvaAndSizes
    dirs = bytearray(16 * 8)
    struct.pack_into("<II", dirs, 5 * 8, reloc_rva, reloc_size)     # Base Relocation Directory
    opt += bytes(dirs)
    assert len(opt) == 0xF0, len(opt)
    put(bytes(opt))
    for s in sections:
        raw_size = align_up(len(s["raw"]), PAGE)
        hdr = s["name"].encode().ljust(8, b"\0")[:8]
        hdr += struct.pack("<IIII", s["memsz"], s["rva"], raw_size, s["rva"])
        hdr += b"\0" * 12 + struct.pack("<I", s["chars"])
        put(hdr)
    assert len(out) <= size_of_headers, (len(out), size_of_headers)
    out.extend(b"\0" * (size_of_headers - len(out)))
    for s in sorted(sections, key=lambda s: s["rva"]):
        assert len(out) <= s["rva"], (len(out), s["rva"])
        out.extend(b"\0" * (s["rva"] - len(out)))
        put(s["raw"])
        out.extend(b"\0" * (align_up(len(s["raw"]), PAGE) - len(s["raw"])))
    return bytes(out), image_base, entry


def main():
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    image = open(sys.argv[1], "rb").read()
    pe, base, entry = build_pe(image)
    open(sys.argv[2], "wb").write(pe)
    print(f"elf2efi: {sys.argv[1]} -> {sys.argv[2]} base={base:#x} entry={entry:#x} size={len(pe)}")


if __name__ == "__main__":
    main()
