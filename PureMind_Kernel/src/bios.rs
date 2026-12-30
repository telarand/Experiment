//! BIOS-путь загрузки (WP-25): ядро запускает собственный загрузчик, а не OVMF.
//!
//! Загрузчик (`tools/boot.S`) в long mode передаёт управление сюда:
//!   • файл ядра (ELF) уже лежит по `KERNEL_FILE`, сегменты скопированы
//!     по адресам линковки;
//!   • identity-страницные таблицы включены (первые 1 ГиБ, страницы 2 МиБ);
//!   • карта памяти e820 — по `E820_BLOCK`.
//!
//! Здесь ядро строит свою полную identity-map из e820 (как из карты UEFI),
//! помечая служебные области загрузчика как зарезервированные, и передаёт
//! управление `kernel_main`. В отличие от UEFI-пути вызывать
//! ExitBootServices не нужно — никакой прошивки, которой надо отдавать
//! управление, здесь нет.

use crate::efi::{MemoryDescriptor, MemoryMap};

/// Адрес заголовка, который загрузчик кладёт перед передачей управления.
pub const BOOT_INFO: u64 = 0x8F800;
const BOOT_MAGIC: u32 = 0x504D4F53; // "PMOS"

const E820_BLOCK: u64 = 0x500;
const KERNEL_FILE: u64 = 0x100000;
const KERNEL_FILE_SECTORS: u64 = 1536;

/// Откуда стартовало ядро: 0 — UEFI-прошивка, 1 — собственный BIOS-загрузчик.
pub static BOOT_SOURCE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

#[repr(C)]
struct BootInfo {
    magic: u32,
    _pad: u32,
    e820_block: u64,
    kernel_file: u64,
}

/// Служебные области загрузчика, которые надо исключить из распределителя
/// кадров: (начало, длина). Адреса согласованы с `tools/boot.S`.
const LOADER_REGIONS: [(u64, u64); 4] = [
    (0x0000_0000, 0x10_0000), // загрузчик: реальный режим, stage2, таблицы страниц, стек
    (0x0010_0000, KERNEL_FILE_SECTORS * 512), // буфер файла ядра
    (0, 0),
    (0, 0), // образ ядра — заполняется при разборе ELF
];

pub extern "C" fn _bios_start(boot_info: u64) -> ! {
    // Путь загрузки для баннера kernel_main: 0 = UEFI (прошивка), 1 = BIOS.
    BOOT_SOURCE.store(1, core::sync::atomic::Ordering::Relaxed);
    crate::console::uart_init();
    let info = unsafe { core::ptr::read_unaligned(boot_info as *const BootInfo) };
    if info.magic != BOOT_MAGIC {
        crate::console::uart_write_str("FATAL: bad boot info magic\r\n");
        halt();
    }
    let image_end = image_end_of(info.kernel_file);
    let map = unsafe { memory_map(&info, image_end) };
    unsafe {
        let pml4 = crate::paging::build_identity_map(&map);
        crate::paging::enable_nxe();
        crate::paging::load_cr3(pml4);
    }
    crate::console::uart_write_str("BIOS boot: own paging active, no firmware\r\n");
    crate::kernel_main();
    halt();
}

fn halt() -> ! {
    loop {
        unsafe { core::arch::asm!("hlt") }
    }
}

/// Последний адрес образа ядра: конец последнего PT_LOAD по vaddr.
fn image_end_of(kernel_file: u64) -> u64 {
    let f = kernel_file as *const u8;
    unsafe {
        let phoff = core::ptr::read_unaligned((f.add(0x20)) as *const u64);
        let phentsize = core::ptr::read_unaligned((f.add(0x36)) as *const u16);
        let phnum = core::ptr::read_unaligned((f.add(0x38)) as *const u16);
        let mut end = 0u64;
        for i in 0..phnum as u64 {
            let ph = f.add((phoff + i * phentsize as u64) as usize);
            if core::ptr::read_unaligned(ph as *const u32) != 1 {
                continue; // PT_LOAD
            }
            let vaddr = core::ptr::read_unaligned(ph.add(16) as *const u64);
            let memsz = core::ptr::read_unaligned(ph.add(40) as *const u64);
            end = end.max(vaddr + memsz);
        }
        end
    }
}

static mut BIOS_DESCRIPTORS: [MemoryDescriptor; 64] = [MemoryDescriptor::ZERO; 64];

/// Карта памяти в формате UEFI из e820: области usable становятся
/// Conventional, зарезервированные — MemoryMappedIO (uncached), служебные
/// области загрузчика вырезаются из usable.
unsafe fn memory_map(info: &BootInfo, image_end: u64) -> MemoryMap {
    let count = core::ptr::read_volatile(info.e820_block as *const u32) as usize;
    let mut regions: [(u64, u64); 16] = [(0, 0); 16]; // usable-области e820 (base, len)
    let mut n = 0usize;
    let entries = (info.e820_block + 4) as *const u8;
    for i in 0..count {
        let e = entries.add(i * 24);
        let base = core::ptr::read_unaligned(e as *const u64);
        let len = core::ptr::read_unaligned(e.add(8) as *const u64);
        let typ = core::ptr::read_unaligned(e.add(16) as *const u64);
        if typ == 1 && len > 0 && n < regions.len() {
            regions[n] = (base, len);
            n += 1;
        }
    }
    let mut reserved = LOADER_REGIONS;
    // Конец образа округляем вверх до страницы: иначе вырезание даёт
    // не выровненный хвост usable-области, и распределитель кадров
    // начинает раздавать не выровненные кадры (карта UEFI всегда
    // выровнена, e820 — нет).
    let image_end = (image_end + 0xFFF) & !0xFFF;
    reserved[3] = (0x1000_0000, image_end - 0x1000_0000);
    let mut d = 0usize;
    let table = unsafe {
        core::ptr::addr_of_mut!(BIOS_DESCRIPTORS).as_mut().unwrap()
    };
    let mut push = |typ: u32, base: u64, len: u64, d: &mut usize| {
        if len == 0 || *d >= table.len() {
            return;
        }
        table[*d] = MemoryDescriptor {
            typ,
            _pad: 0,
            phys_start: base,
            _virt_start: 0,
            num_pages: (len + 0xFFF) / 0x1000,
            attribute: 0,
        };
        *d += 1;
    };
    // Зарезервированные области — отдельно (uncached, не кадры).
    for &(base, len) in reserved.iter() {
        if len > 0 {
            push(11, base, len, &mut d);
        }
    }
    // MMIO-области, которые SeaBIOS перечисляет в e820 (тип 2), и PCI-дыра
    // между верхом RAM и 4 ГиБ: там живут BAR устройств (e1000 0xFEBC0000,
    // LAPIC 0xFEE00000 и т.д.). UEFI-путь получает их как MemoryMappedIO
    // от прошивки; здесь строим то же самое сами.
    let mut ram_top = 0u64;
    for i in 0..count {
        let e = entries.add(i * 24);
        let base = core::ptr::read_unaligned(e as *const u64);
        let len = core::ptr::read_unaligned(e.add(8) as *const u64);
        let typ = core::ptr::read_unaligned(e.add(16) as *const u64);
        let end = base + len;
        if end <= 0x1_0000_0000 {
            if typ == 1 {
                if end > ram_top {
                    ram_top = end;
                }
            } else if len > 0 {
                push(11, base, len, &mut d);
            }
        }
    }
    let hole_base = (ram_top + 0xFFF) & !0xFFF;
    if hole_base < 0x1_0000_0000 {
        push(11, hole_base, 0x1_0000_0000 - hole_base, &mut d);
    }
    // Usable-области e820 за вычетом служебных.
    for i in 0..n {
        let mut base = regions[i].0;
        let end = base + regions[i].1;
        // Области отсортированы по базам, служебные — известные окна.
        let mut cuts: [(u64, u64); 8] = [(0, 0); 8];
        let mut cn = 0usize;
        for &(rb, rl) in reserved.iter() {
            if rl == 0 {
                continue;
            }
            let re = rb + rl;
            if rb < end && re > base {
                cuts[cn] = (rb, re);
                cn += 1;
            }
        }
        for a in 0..cn {
            for b in a + 1..cn {
                if cuts[b].0 < cuts[a].0 {
                    cuts.swap(a, b);
                }
            }
        }
        for &(cb, ce) in cuts[..cn].iter() {
            if cb > base {
                push(7, base, cb - base, &mut d);
            }
            base = base.max(ce);
        }
        if base < end {
            push(7, base, end - base, &mut d);
        }
    }
    MemoryMap {
        key: 0,
        descriptor_size: core::mem::size_of::<MemoryDescriptor>(),
        descriptor_count: d,
        descriptor_ptr: table.as_ptr(),
    }
}
