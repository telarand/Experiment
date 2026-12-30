//! Загрузчик пользовательской программы (WP-20, WP-26): ELF64, линкованный
//! как PIE.
//!
//! Образ приходит из магазина программ на диске (`programs.rs`, WP-26) или
//! из встроенной копии (`main.rs::start_user_cortex`). Сегменты `PT_LOAD`
//! копируются в окно программы — регион пользователя (`paging::USER_VA_BASE`),
//! сдвинутый относительно адреса линковки на номер окна. Поэтому абсолютные
//! слова образа (записи `R_X86_64_RELATIVE`) получают сдвиг окна при загрузке
//! (`relocate_page`), а после копирования страница проверяется на оставшиеся
//! адреса линковки (`reject_absolute_refs`).


const PT_LOAD: u32 = 1;

/// Прочитать `size` байт поля заголовка/программного заголовка ELF.
fn field(image: &[u8], offset: usize, size: usize) -> Option<u64> {
    let bytes = image.get(offset..offset + size)?;
    let mut v = 0u64;
    for (i, &b) in bytes.iter().enumerate() {
        v |= (b as u64) << (8 * i);
    }
    Some(v)
}

/// Разобрать ELF64 для x86-64. Возвращает адрес точки входа.
pub fn parse(image: &[u8]) -> Option<u64> {
    if image.get(0..4)? != b"\x7fELF" {
        return None;
    }
    if image.get(4)? != &2 || image.get(5)? != &1 {
        return None; // не ELF64 / не little-endian
    }
    if field(image, 0x12, 2)? != 62 {
        return None; // не x86-64
    }
    Some(field(image, 0x18, 8)?) // e_entry
}

/// Загрузить все `PT_LOAD`-сегменты программы в новое окно.
///
/// `window` — начало окна программы в регионе Ring 3; образ должен быть
/// слинкован для `BASE` (первого окна), поэтому адреса сдвигаются на
/// `window - BASE`. Для каждой страницы выделяется кадр; страницы сегментов
/// с правом исполнения помечаются RX (запись запрещена), остальные — RW|NX.
/// Возвращает точку входа и число отображённых страниц.
pub fn load_windowed(image: &[u8], window: u64) -> Result<(u64, usize), &'static str> {
    let entry = parse(image).ok_or("bad ELF")?;
    if entry < BASE_LINK || entry >= BASE_LINK + crate::paging::USER_PROGRAM_WINDOW {
        return Err("entry outside link window");
    }
    let shift = window as i64 - BASE_LINK as i64;
    let phoff = field(image, 0x20, 8).ok_or("bad e_phoff")? as usize;
    let phentsize = field(image, 0x36, 2).ok_or("bad e_phentsize")? as usize;
    let phnum = field(image, 0x38, 2).ok_or("bad e_phnum")? as usize;
    if phentsize < 56 || phnum == 0 || phnum > 16 {
        return Err("bad program headers");
    }
    let mut pages = 0usize;
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        if field(image, ph, 4).ok_or("bad phdr")? != PT_LOAD as u64 {
            continue;
        }
        let flags = field(image, ph + 4, 4).ok_or("bad p_flags")?;
        let offset = field(image, ph + 8, 8).ok_or("bad p_offset")? as usize;
        let vaddr = field(image, ph + 16, 8).ok_or("bad p_vaddr")?;
        let filesz = field(image, ph + 32, 8).ok_or("bad p_filesz")? as usize;
        let memsz = field(image, ph + 40, 8).ok_or("bad p_memsz")? as usize;
        if memsz < filesz {
            return Err("memsz < filesz");
        }
        let executable = flags & 1 != 0; // PF_X
        let start = (vaddr as i64 + shift) as u64 & !0xFFF;
        let end = ((vaddr as i64 + shift) as u64).checked_add(memsz as u64).ok_or("overflow")?;
        let end = (end + 0xFFF) & !0xFFF;
        let mut va = start;
        while va < end {
            let frame = crate::paging::alloc_frame().ok_or("out of frames")?;
            let dst = crate::paging::frame_ptr(frame);
            unsafe { core::ptr::write_bytes(dst, 0, 4096) };
            // Часть страницы, приходящаяся на файл.
            let page_off = va as i64 - (vaddr as i64 + shift);
            let copy_from = offset as i64 + page_off;
            if copy_from >= 0 && (copy_from as usize) < offset + filesz {
                let n = ((offset + filesz) as i64 - copy_from).min(4096) as usize;
                let src = image.get(copy_from as usize..copy_from as usize + n).ok_or("segment outside file")?;
                unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), dst, n) };
            }
            relocate_page(image, dst, va, shift)?;
            reject_absolute_refs(dst, shift)?;
            crate::paging::map_user_page(va, frame, executable)?;
            pages += 1;
            va += 4096;
        }
    }
    Ok(((entry as i64 + shift) as u64, pages))
}

/// Адрес, по которому программа слинкована (первое окно региона).
pub const BASE_LINK: u64 = crate::paging::USER_VA_BASE;

/// Применить к странице образа перемещения `R_X86_64_RELATIVE`.
///
/// Имя секции по смещению в таблице имён (`strtab == usize::MAX` — таблицы нет).
fn section_name<'a>(image: &'a [u8], strtab: usize, off: usize) -> Option<&'a str> {
    let start = strtab.checked_add(off)?;
    let rest = image.get(start..)?;
    let end = rest.iter().position(|&b| b == 0)?;
    core::str::from_utf8(&rest[..end]).ok()
}

/// Окно программы сдвинуто относительно [`BASE_LINK`] на `shift`, поэтому
/// каждое абсолютное слово образа (например, слот `.got` со ссылкой на
/// `memcpy`) должно получить этот сдвиг. Программы линкуются как PIE, и
/// такие слова перечислены в секциях RELA образа; здесь к странице
/// `dst` (виртуальный диапазон `[va, va + 4096)` в окне) применяются
/// записи, чей адрес попадает в эту страницу. Прочие типы перемещений
/// не поддерживаются — для статической программы их быть не должно.
fn relocate_page(image: &[u8], dst: *mut u8, va: u64, shift: i64) -> Result<(), &'static str> {
    if shift == 0 {
        return Ok(());
    }
    let shoff = field(image, 0x28, 8).ok_or("bad e_shoff")? as usize;
    let shentsize = field(image, 0x3A, 2).ok_or("bad e_shentsize")? as usize;
    let shnum = field(image, 0x3C, 2).ok_or("bad e_shnum")? as usize;
    if shentsize < 64 || shnum > 64 {
        return Err("bad section headers");
    }
    let shstrndx = field(image, 0x3E, 2).ok_or("bad e_shstrndx")? as usize;
    // Таблица имён секций; `usize::MAX` — её нет (тогда имена не читаются).
    let shstr_off = if shstrndx < shnum {
        field(image, shoff + shstrndx * shentsize + 24, 8).ok_or("bad section header")? as usize
    } else {
        usize::MAX
    };
    let page_lo = va as i64;
    let page_hi = (va + 4096) as i64;
    for s in 0..shnum {
        let sh = shoff + s * shentsize;
        let sh_type = field(image, sh + 4, 4).ok_or("bad section header")?;
        let name_off = field(image, sh, 4).ok_or("bad section header")? as usize;
        let loader_only = sh_type == 4
            || sh_type == 6
            || section_name(image, shstr_off, name_off) == Some(".got.plt");
        if !loader_only {
            continue;
        }
        let sh_addr = field(image, sh + 16, 8).ok_or("bad section header")? as i64 + shift;
        let sh_size = field(image, sh + 32, 8).ok_or("bad section header")? as i64;
        if sh_type == 4 {
            let off = field(image, sh + 24, 8).ok_or("bad section header")? as usize;
            let end = off.checked_add(sh_size as usize).ok_or("overflow")?;
            if sh_size % 24 != 0 || end > image.len() {
                return Err("bad rela section");
            }
            for r in (off..end).step_by(24) {
                let r_offset = field(image, r, 8).ok_or("bad rela")?;
                let r_info = field(image, r + 8, 8).ok_or("bad rela")?;
                let r_addend = field(image, r + 16, 8).ok_or("bad rela")? as i64;
                let target = r_offset as i64 + shift;
                if target < page_lo || target + 8 > page_hi {
                    continue;
                }
                let (kind, sym) = (r_info & 0xFFFF, r_info >> 32);
                if kind != 8 && !(kind == 1 && sym == 0) {
                    return Err("unsupported relocation");
                }
                let value = (r_addend + shift) as u64;
                unsafe {
                    core::ptr::write_unaligned(
                        dst.add((target - page_lo) as usize) as *mut u64,
                        value,
                    );
                }
            }
        }
        // Секции динамического загрузчика (.rela*, .dynamic, .got.plt)
        // программе не нужны, а их поля содержат адреса линковки — в памяти
        // программы они очищаются (иначе срабатывает `reject_absolute_refs`).
        let lo = sh_addr.max(page_lo);
        let hi = (sh_addr + sh_size).min(page_hi);
        if lo < hi {
            unsafe { core::ptr::write_bytes(dst.add((lo - page_lo) as usize), 0, (hi - lo) as usize) };
        }
    }
    Ok(())
}

/// Контроль после перемещений: в странице окна, сдвинутого относительно
/// адресов линковки, не должно остаться слов, равных адресам линковки, —
/// иначе ссылка из окна 1 ведёт в окно 0, в чужую программу.
///
/// С одинаковыми образами в обоих окнах такая ошибка незаметна; с разными
/// вызов `memcpy` через `.got` попадал в середину чужой инструкции
/// (DEBT №26). Поэтому это условие загрузки, а не диагностика.
fn reject_absolute_refs(dst: *mut u8, shift: i64) -> Result<(), &'static str> {
    if shift == 0 {
        return Ok(());
    }
    let page = unsafe { core::slice::from_raw_parts(dst, 4096) };
    let lo = BASE_LINK;
    let hi = BASE_LINK + crate::paging::USER_PROGRAM_WINDOW;
    for chunk in page.chunks_exact(8) {
        let word = u64::from_le_bytes(core::array::from_fn(|i| chunk[i]));
        if word >= lo && word < hi {
            return Err("image has absolute link-time references");
        }
    }
    Ok(())
}

/// Виртуальный адрес вершины стека программы в окне `window` (растёт вниз).
pub fn stack_top(window: u64) -> u64 {
    window + crate::paging::USER_PROGRAM_WINDOW - 16
}

/// Отобразить стек программы: страницы RW|NX в конце окна.
pub fn map_stack(window: u64) -> Result<usize, &'static str> {
    let top = window + crate::paging::USER_PROGRAM_WINDOW;
    let mut va = top - crate::paging::USER_STACK_BYTES;
    let mut n = 0;
    while va < top {
        let frame = crate::paging::alloc_frame().ok_or("out of frames")?;
        unsafe { core::ptr::write_bytes(crate::paging::frame_ptr(frame), 0, 4096) };
        crate::paging::map_user_page(va, frame, false)?;
        n += 1;
        va += 4096;
    }
    Ok(n)
}

