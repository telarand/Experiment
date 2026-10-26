//! Identity-map (PML4/PDPT/PDT, страницы 2 MiB) + загрузка собственного CR3.
//!
//! Идентичное отображение VA == PA строится по карте памяти UEFI. RAM — с
//! атрибутом write-back, MMIO — uncacheable (PCD|PWT). LAPIC (0xFEE00000)
//! вмапливается явно: прошивка может не отдать его отдельным дескриптором.

pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
pub const PWT: u64 = 1 << 3;
pub const PCD: u64 = 1 << 4;
pub const HUGE: u64 = 1 << 7; // PS: 2 MiB-страница в записи PDT

/// Флаги 2 MiB-страницы: RAM (write-back).
const WB_2M: u64 = PRESENT | WRITABLE | HUGE;
/// Флаги 2 MiB-страницы: MMIO (uncacheable).
const UC_2M: u64 = PRESENT | WRITABLE | HUGE | PWT | PCD;

const MEM_MMIO: u32 = 11; // EFI MemoryMappedIO
const TWO_MB: u64 = 0x20_0000;
/// Число PDT: покрывает 0..4 ГиБ (RAM 512 MiB + MMIO < 4G в QEMU).
const PDT_COUNT: usize = 4;

#[repr(C, align(4096))]
struct PageTable([u64; 512]);

const ZERO_TABLE: PageTable = PageTable([0; 512]);

static mut PML4: PageTable = ZERO_TABLE;
/// PDPT для PML4[0] (0..512 ГиБ).
static mut PDPT: PageTable = ZERO_TABLE;
/// PDT для PDPT[0..4] (0..4 ГиБ).
static mut PDTS: [PageTable; PDT_COUNT] = [ZERO_TABLE; PDT_COUNT];

use crate::efi::{MemoryDescriptor, MemoryMap};

/// Мапить ли тип памяти. Пропускаем IOPortSpace и PalCode — это не адресная
/// память (I/O-порты / IA32-легаси). Остальное мапим с запасом: over-map
/// резервированных/неиспользуемых областей безвреден, т.к. ядро их не трогает.
fn should_map(t: u32) -> bool {
    t != 12 && t != 13
}

/// Построить identity-map по карте памяти. Возвращает физический адрес PML4.
pub unsafe fn build_identity_map(map: &MemoryMap) -> u64 {
    unsafe {
        for e in PML4.0.iter_mut() {
            *e = 0;
        }
        for e in PDPT.0.iter_mut() {
            *e = 0;
        }
        for t in PDTS.iter_mut() {
            for e in t.0.iter_mut() {
                *e = 0;
            }
        }

        // PML4[0] -> PDPT (0..512 ГиБ — для наших адресов достаточно).
        PML4.0[0] = (PDPT.0.as_ptr() as u64) | PRESENT | WRITABLE;

        // Проход по карте с шагом descriptor_size (может быть 48 на EDK2).
        let base = map.descriptor_ptr as *const u8;
        for i in 0..map.descriptor_count {
            let d = &*(base.add(i * map.descriptor_size) as *const MemoryDescriptor);
            if !should_map(d.typ) {
                continue;
            }
            let flags = if d.typ == MEM_MMIO { UC_2M } else { WB_2M };
            let end = d.phys_start + d.num_pages * 0x1000;
            map_range(d.phys_start, end, flags);
        }

        // Защитная подстраховка: LAPIC вмапливаем всегда (uncacheable).
        map_range(0xFEE0_0000, 0xFEE0_0000 + 0x1000, UC_2M);

        // VA == PA (UEFI грузит приложение identity-mapped), поэтому адрес
        // статической таблицы и есть её физический адрес для CR3.
        PML4.0.as_ptr() as u64
    }
}

/// Вмапить диапазон [start, end) страницами 2 MiB (с округлением по 2 MiB).
unsafe fn map_range(start: u64, end: u64, flags: u64) {
    if end <= start {
        return;
    }
    let mut addr = start & !(TWO_MB - 1);
    let end_aligned = (end + TWO_MB - 1) & !(TWO_MB - 1);
    while addr < end_aligned {
        unsafe {
            set_2m(addr, flags);
        }
        addr += TWO_MB;
    }
}

/// Поставить 2 MiB-запись для выровненного по 2 MiB адреса.
unsafe fn set_2m(addr: u64, flags: u64) {
    let pml4_idx = ((addr >> 39) & 0x1FF) as usize;
    let pdpt_idx = ((addr >> 30) & 0x1FF) as usize;
    let pdt_idx = ((addr >> 21) & 0x1FF) as usize;
    if pml4_idx != 0 || pdpt_idx >= PDT_COUNT {
        // За пределами 0..4 ГиБ — в QEMU таких адресов не будет.
        return;
    }
    unsafe {
        PDPT.0[pdpt_idx] = (PDTS[pdpt_idx].0.as_ptr() as u64) | PRESENT | WRITABLE;
        PDTS[pdpt_idx].0[pdt_idx] = addr | flags;
    }
}

/// Загрузить собственный CR3 (загрузка CR3 сама инвалидирует TLB).
pub unsafe fn load_cr3(pml4_phys: u64) {
    // SAFETY: pml4_phys — физический адрес PML4, построенной build_identity_map.
    unsafe {
        core::arch::asm!("mov cr3, {}", in(reg) pml4_phys, options(nostack));
    }
}

/// Вмапить 2 MiB-страницу, содержащую `addr`, как uncacheable MMIO.
///
/// Добавляет запись поверх уже построенной identity-map (таблицы не обнуляет).
/// Используется для e1000 BAR0 — прошивка может не отдать PCI MMIO-окно
/// отдельным дескриптором карты.
pub unsafe fn map_mmio_2m(addr: u64) {
    unsafe {
        set_2m(addr & !(TWO_MB - 1), UC_2M);
    }
}
