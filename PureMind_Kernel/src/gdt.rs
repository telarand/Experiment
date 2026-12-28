//! GDT с user-сегментами (DPL=3) и TSS — шаг к Ring 3 (WP-18).
//!
//! До WP-18 ядро использовало GDT прошивки OVMF (CS=0x38, SS=0x30). Для
//! Ring 3 нужны user-сегменты, которых в GDT OVMF нет — поэтому грузим свою
//! GDT: kernel CS/SS (CPL 0), user CS/SS (DPL 3), TSS с RSP0 (стек ядра для
//! перехода 3->0 по прерыванию/syscall).
//!
//! Замена GDT меняет смысл текущих CS/SS (селекторы OVMF: 0x38/0x30), поэтому
//! после `lgdt` сегменты **немедленно** перезагружаются: CS — дальним возвратом,
//! SS/DS/ES — `mov`. Прерывания в этот момент выключены (init идёт до `sti`),
//! значит между `lgdt` и перезагрузкой CS прерывание не может прийти на
//! устаревший селектор.

use x86_64::instructions::segmentation::{Segment, DS, ES, SS};
use x86_64::instructions::tables::load_tss;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;
use x86_64::VirtAddr;

/// Стек ядра для перехода Ring 3 -> Ring 0 (TSS.RSP0).
const KERNEL_STACK_SIZE: usize = 16 * 1024;
static mut KERNEL_STACK: [u8; KERNEL_STACK_SIZE] = [0; KERNEL_STACK_SIZE];

static mut TSS: TaskStateSegment = TaskStateSegment::new();
static mut GDT: GlobalDescriptorTable = GlobalDescriptorTable::new();

/// Выбранные селекторы (нужны для кадра `iretq` в Ring 3 — шаг WP-18b).
#[derive(Clone, Copy)]
pub struct Selectors {
    pub kernel_code: u16,
    pub kernel_data: u16,
    pub user_code: u16,
    pub user_data: u16,
    pub tss: u16,
}

/// Перезагрузка CS дальним возвратом (`lgdt` не меняет CS).
///
/// На входе rcx = новый селектор CS (MSVC ABI: первый аргумент в rcx).
core::arch::global_asm!(
    ".global pmos_reload_cs",
    "pmos_reload_cs:",
    "    push rcx",                       // селектор нового CS (8 байт на стек)
    "    lea rax, [rip + pmos_reload_cs_after]",
    "    push rax",                       // адрес возврата
    "    retfq",                          // pops RIP, затем CS
    "pmos_reload_cs_after:",
    "    ret",
);

extern "C" {
    fn pmos_reload_cs(cs: u16);
}

/// Инициализировать GDT + TSS: загрузить GDT, перезагрузить сегменты, `ltr`.
///
/// Вызывать **до** `interrupts::InterruptManager::init()`: тот захватит CS/SS
/// уже из нашей GDT для кадров `iretq` новых нитей.
pub fn init() -> Selectors {
    // SAFETY: единственный инициализатор, прерывания ещё выключены.
    unsafe {
        // RSP0 — вершина стека ядра, выровнена по 16.
        let stack_top = (core::ptr::addr_of!(KERNEL_STACK) as usize + KERNEL_STACK_SIZE) & !0xF;
        TSS.privilege_stack_table[0] = VirtAddr::new(stack_top as u64);

        let kernel_code = GDT.append(Descriptor::kernel_code_segment());
        let kernel_data = GDT.append(Descriptor::kernel_data_segment());
        let user_data = GDT.append(Descriptor::user_data_segment());
        let user_code = GDT.append(Descriptor::user_code_segment());
        let tss_sel = GDT.append(Descriptor::tss_segment(&TSS));

        // lgdt. Кэшированные дескрипторы текущих CS/SS валидны до явной
        // перезагрузки — поэтому сразу после загрузки перезагружаем сегменты.
        GDT.load();
        pmos_reload_cs(kernel_code.0);
        SS::set_reg(kernel_data);
        DS::set_reg(kernel_data);
        ES::set_reg(kernel_data);

        // TSS -> TR (нужен для 3->0 по прерыванию/syscall).
        load_tss(tss_sel);

        Selectors {
            kernel_code: kernel_code.0,
            kernel_data: kernel_data.0,
            // RPL=3 у user-селекторов: по ним iretq уйдёт в Ring 3.
            user_code: (user_code.0 & !3) | 3,
            user_data: (user_data.0 & !3) | 3,
            tss: tss_sel.0,
        }
    }
}
