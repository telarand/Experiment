//! Управление прерываниями Pure Mind OS — WP-3 «Ритм жизни».
//!
//! Архитектура выработана по результатам research spike WP-3 (2026-10-12).
//!
//! ## Корень старого Triple Fault (блокер #6 — канон исправлен)
//!
//! Раньше считалось, что `sti` + `extern "x86-interrupt"` падают из-за конфликта
//! сегментов UEFI. Эмпирические дампы QEMU опровергли это: сегменты прошивки
//! (CS=0x38, SS=0x30, CPL 0) **полностью валидны**. Истинная причина:
//!
//! 1. Таймером OVMF управляет **Local APIC** на векторе **0x20** (период 10 мс),
//!    а не 8259/PIT. Всё время работы ядра IF=0 → первый тик висит pending.
//! 2. Старый `InterruptManager::init()` заменял полный 256-векторный IDT прошивки
//!    на таблицу, где present **только** вектор 14 (#PF).
//! 3. В момент `sti`: pending 0x20 → not-present гейт → #GP → not-present →
//!    #DF → not-present → **Triple Fault**.
//!
//! ## Решение
//!
//! - **Своя IDT на все 256 векторов, все present** — каскад #GP→#DF→TF
//!   структурно невозможен (not-present гейт не существует).
//! - **Свой GDT НЕ нужен** (CS=0x38/SS=0x30 валидны при CPL 0; перезагрузка
//!   сегментов — риск для UEFI-сервисов без выгоды).
//! - **TSS/IST НЕ используются** (TR=0 у прошивки; при CPL 0→0 кадр и так
//!   валиден на текущем стеке).
//! - **Тик — LAPIC-таймер на векторе 0x20**, уже настроенный OVMF. PIT/8259
//!   прошивкой не используются → маскируем 8259, `init_pit` удалён.
//! - EOI определяется **в рантайме** по режиму APIC (xAPIC → MMIO 0xFEE000B0,
//!   x2APIC → MSR 0x80B).
//!
//! ⛔ Paging не активируется (отдельный блокер, WP-3 его не касается).

use core::sync::atomic::{AtomicU16, Ordering};
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame};
use x86_64::VirtAddr;

/// Вектор таймера Local APIC, настроенный прошивкой OVMF (10 мс).
const TIMER_VECTOR: u8 = 0x20;

/// Вектор кооперативной уступки процессора (программное прерывание).
/// Идёт в тот же ASM-трамплин, что и таймер — отличий в кадре нет.
const YIELD_VECTOR: u8 = 0x40;

/// Начальный счёт LAPIC-таймера (periodic, divide-by-2).
///
/// Эмпирически: OVMF-конфигурация считала ~385M тиков за несколько мс
/// (частота LAPIC в QEMU много выше CPU), поэтому 0x100000 (1M) даёт
/// период порядка десятков мс — достаточно часто для вытеснения, но не
/// настолько, чтобы завалить ядро тиками.
const TIMER_INITIAL_COUNT: u32 = 0x100_000;

/// MSR IA32_APIC_BASE — определить режим APIC.
const MSR_IA32_APIC_BASE: u32 = 0x1B;
/// Бит EXTENDED (x2APIC enable) в IA32_APIC_BASE.
const APIC_BASE_EXTD: u64 = 1 << 10;

/// Базовый физический адрес регистра EOI в xAPIC-режиме.
const XAPIC_EOI_MMIO: u64 = 0xFEE0_00B0;
/// MSR для EOI в x2APIC-режиме.
const X2APIC_EOI_MSR: u32 = 0x80B;

/// IDT — static mut обосновано (как и в WP-0): `load()` требует `&'static mut`,
/// а guard `spin::Mutex` живёт недостаточно долго (E0597). Перерабатывается
/// вместе с подъёмом собственного трамплина.
pub static mut IDT: InterruptDescriptorTable = InterruptDescriptorTable::new();

/// Счётчик тиков таймера — улика шага 2: растёт ≈100 раз/сек.
pub static mut TICKS: u64 = 0;

/// Сегменты кода и стека, выставленные прошивкой UEFI (OVMF: CS=0x38, SS=0x30).
///
/// Захватываются один раз при `init` — hardcoded константы здесь стали бы
/// бомбой: кадр `iretq` для свежей нити должен содержать те же селекторы,
/// что использует процессор, иначе первый же старт нити даст #GP.
pub(crate) static KERNEL_CS: AtomicU16 = AtomicU16::new(0);
pub(crate) static KERNEL_SS: AtomicU16 = AtomicU16::new(0);

/// Безопасное чтение счётчика тиков (из основного контекста).
pub fn ticks() -> u64 {
    // SAFETY: чтение выровненного u64 по статическому адресу; перекрытие
    // возможно только из обработчика таймера, а чтение не разрушает данные.
    unsafe { core::ptr::read_volatile(&raw const TICKS) }
}

/// Вызывается из ASM-трамплина на каждом тике таймера.
///
/// Инкремент счётчика тиков + EOI контроллеру LAPIC. Порядок именно такой:
/// сначала EOI, потом планировщик — пока мы выбираем нить, LAPIC уже
/// готов доставить следующий тик.
pub(crate) fn on_timer_tick() {
    // SAFETY: атомарный инкремент по статическому адресу; трамплин выполняется
    // с выключенным IF — гонки с другим обработчиком нет.
    unsafe {
        TICKS += 1;
    }
    send_eoi();
}

/// true, если APIC работает в режиме x2APIC (EOI через MSR, не MMIO).
fn is_x2apic() -> bool {
    // SAFETY: rdmsr — привилегированная инструкция, мы в CPL 0; MSR доступен.
    let base = unsafe { rdmsr(MSR_IA32_APIC_BASE) };
    base & APIC_BASE_EXTD != 0
}

/// Подтверждение прерывания (End Of Interrupt) для Local APIC.
///
/// Режим определяется один раз при инициализации и кэшируется: MMIO-окно
/// xAPIC в QEMU/certain-настройках может быть размонтировано, поэтому
/// решение принимается по фактическому значению IA32_APIC_BASE.
fn send_eoi() {
    static mut MODE: Option<bool> = None;
    // SAFETY: однократная ленивая инициализация; прерывания в этот момент
    // выключены (interrupt-gate), гонки нет.
    let x2 = unsafe {
        if let Some(m) = MODE {
            m
        } else {
            let m = is_x2apic();
            MODE = Some(m);
            m
        }
    };

    if x2 {
        // SAFETY: wrmsr в CPL 0; MSR EOI определён для x2APIC.
        unsafe { wrmsr(X2APIC_EOI_MSR, 0) };
    } else {
        // SAFETY: запись 0 в EOI-регистр xAPIC. Регистр 32-битный
        // (Intel SDM 10.8.5) — пишем u32, а не u64: 8-байтная запись в
        // 4-байтный регистр может перезаписать соседнее смещение 0xB4.
        unsafe { write_lapic32(0xB0, 0) };
    }
}

// ASM-трамплины, определённые в `main.rs` через `global_asm!`.
//
// Векторы 0x20 (таймер) и 0x40 (кооперативная уступка) ссылаются на них.
// Трамплин сам управляет кадром `iretq` и переключением стека —
// `extern "x86-interrupt"` здесь не подходит: компилятор не знает, что мы
// меняем стек, и кадр возврата оказывается не на вершине.
extern "C" {
    fn timer_handler_asm();
    fn yield_handler_asm();
}

/// Обработчик-заглушка для всех остальных векторов.
///
/// Никогда не возвращается — поэтому дополнительный error code на стеке
/// (для исключений 8, 10–14, 17, 21, 29, 30) не нарушает выравнивание:
/// `iretq` не выполняется. Цель — лишь иметь present-гейт, чтобы каскад
/// #GP→#DF→Triple Fault был невозможен.
#[allow(dead_code)]
pub extern "x86-interrupt" fn default_handler(_stack_frame: InterruptStackFrame) {
    loop {
        core::hint::spin_loop();
    }
}

/// Обработчик критических исключений для рефлекторной защиты (WP-11).
///
/// Заменяет `default_handler` для векторов #PF, #SS, #GP, #DF.
///
/// Действия:
///   1. Пытается захватить `SCHEDULER` через `try_lock` (нельзя блокировать).
///   2. Если лок получен и текущий поток — не главная нить, перезапускает
///      упавший нейрон через `stem::restart_neuron`.
///   3. Пишет диагностическое сообщение в stdout.
///   4. Отпускает лок и вызывает `schedule()` (int 0x40) для переключения
///      контекста.
///
/// Если `try_lock` не удался или scheduler не проинициализирован —
/// бесконечный спин (как `default_handler`).
#[no_mangle]
pub extern "x86-interrupt" fn emergency_handler(_stack_frame: InterruptStackFrame) {
    // Пытаемся захватить планировщик без блокировки.
    let mut guard = match crate::SCHEDULER.try_lock() {
        Some(g) => g,
        None => {
            // Лок занят — не можем безопасно перезапустить нейрон.
            loop {
                core::hint::spin_loop();
            }
        }
    };

    let Some(sched) = guard.as_mut() else {
        // Планировщик ещё не создан.
        drop(guard);
        loop {
            core::hint::spin_loop();
        }
    };

    let current = sched.current_thread;
    if current != crate::scheduler::MAIN_THREAD {
        if let Some(thread) = sched.threads[current].as_mut() {
            let neuron_id = thread.id;
            // Перезапуск нейрона.
            crate::stem::restart_neuron(thread, sched.global_ticks);
            // Диагностика — напрямую в UART (после отказа от uefi-services
            // протокол ConOut прошивки недоступен).
            crate::console::uart_write_str("Emergency: neuron ");
            crate::console::uart_write_dec(neuron_id as u64);
            crate::console::uart_write_str(" restarted due to exception\r\n");
        }
    }

    drop(guard);

    // Переключение контекста — даём другим нейронам шанс.
    unsafe {
        crate::scheduler::LimbicScheduler::schedule();
    }

    // Сюда управление не вернётся.
    loop {
        core::hint::spin_loop();
    }
}

/// Заполнить ВСЕ 256 векторов IDT present-обработчиками.
///
/// Ключевой инвариант WP-3: not-present гейт не должен существовать никогда.
/// Все векторы получают заглушку, таймер (0x20) — настоящий обработчик.
fn fill_all_vectors() {
    // SAFETY: единственный писатель IDT при инициализации; прерывания ещё
    // выключены, `load()` будет вызван позже.
    unsafe {
        // Векторы 32..=255 — внешние прерывания (interrupts[] — private,
        // но крейт даёт slice_mut по диапазону).
        for entry in IDT.slice_mut(32..=255) {
            entry.set_handler_addr(VirtAddr::new(default_handler as *const () as usize as u64));
        }

        // Исключения 0..=31 — public-поля крейта. Всем ставим заглушку;
        // конкретные (важные) можно будет уточнить позже.
        // ⚠️ Векторы 9 (coprocessor_segment_overrun), 15, 22–27, 31 (reserved)
        //    имеют private-поля в крейте и НЕ заполняются: они зарезервированы
        //    спецификацией x86-64 и никогда не доставляются процессором, поэтому
        //    not-present гейт по ним не может дать каскад #GP→#DF→TF.
        macro_rules! set_exc {
            ($field:ident) => {
                IDT.$field
                    .set_handler_addr(VirtAddr::new(default_handler as *const () as usize as u64));
            };
        }
        set_exc!(divide_error);
        set_exc!(debug);
        set_exc!(non_maskable_interrupt);
        set_exc!(breakpoint);
        set_exc!(overflow);
        set_exc!(bound_range_exceeded);
        set_exc!(invalid_opcode);
        set_exc!(device_not_available);
        set_exc!(double_fault);
        set_exc!(invalid_tss);
        set_exc!(segment_not_present);
        set_exc!(stack_segment_fault);
        set_exc!(general_protection_fault);
        set_exc!(page_fault);
        set_exc!(x87_floating_point);
        set_exc!(alignment_check);
        set_exc!(machine_check);
        set_exc!(simd_floating_point);
        set_exc!(virtualization);
        set_exc!(cp_protection_exception);
        set_exc!(hv_injection_exception);
        set_exc!(vmm_communication_exception);
        set_exc!(security_exception);

        // WP-11: критические исключения — обработчик с рефлекторной защитой.
        // Эти векторы заменяют default_handler на emergency_handler.
        IDT.double_fault
            .set_handler_addr(VirtAddr::new(emergency_handler as *const () as usize as u64));
        IDT.stack_segment_fault
            .set_handler_addr(VirtAddr::new(emergency_handler as *const () as usize as u64));
        IDT.general_protection_fault
            .set_handler_addr(VirtAddr::new(emergency_handler as *const () as usize as u64));
        IDT.page_fault
            .set_handler_addr(VirtAddr::new(emergency_handler as *const () as usize as u64));

        // Таймер — ASM-трамплин: сохраняет полный контекст, шлёт EOI,
        // переключает нить через `timer_preempt` и возвращается через `iretq`.
        IDT.slice_mut(TIMER_VECTOR..=TIMER_VECTOR)[0]
            .set_handler_addr(VirtAddr::new(timer_handler_asm as *const () as usize as u64));

        // Кооперативная уступка (int 0x40) — тот же механизм переключения,
        // но без EOI (программное прерывание не нужно подтверждать).
        IDT.slice_mut(YIELD_VECTOR..=YIELD_VECTOR)[0]
            .set_handler_addr(VirtAddr::new(yield_handler_asm as *const () as usize as u64));
    }
}

pub struct InterruptManager;

impl InterruptManager {
    /// Инициализировать полную IDT и загрузить её в процессор.
    ///
    /// Вызывается **до** `sti`: пока прерывания выключены, заменяем IDT
    /// прошивки на свою (все 256 векторов present). Маскируем 8259 — OVMF
    /// им не пользуется, а немаскированный IRQ0 может дублировать вектор 0x20.
    pub fn init() {
        // Маскируем все 16 линий 8259 (оба PIC): 0x21 (master data) и
        // 0xA1 (slave data) ← 0xFF. Командные порты 0x20/0xA0 не трогаем —
        // достаточно запретить маской.
        unsafe {
            core::arch::asm!("out 0xA1, al", in("al") 0xFFu8);
            core::arch::asm!("out 0x21, al", in("al") 0xFFu8);
        }

        // Захватываем сегменты прошивки — они нужны для построения кадра
        // `iretq` свежей нити (см. scheduler::build_start_frame).
        // SAFETY: чтение селекторов в CPL 0, без побочных эффектов.
        KERNEL_CS.store(unsafe { read_cs() }, Ordering::Relaxed);
        KERNEL_SS.store(unsafe { read_ss() }, Ordering::Relaxed);

        fill_all_vectors();

        unsafe {
            IDT.load();
        }
    }

    pub fn enable() {
        unsafe { core::arch::asm!("sti"); }
    }

    /// Настроить LAPIC-таймер на вектор 0x20, periodic, без маски.
    ///
    /// OVMF оставляет таймер **замаскированным** (LVT bit 16), с вектором 0x05
    /// и начальным счётом 0xFFFFFFFF — счётчик крутится, но тик никогда не
    /// доставляется (подтверждено дампом: LVT=0x30005, IRR=0, ticks=0).
    /// Перепрограммируем сами: periodic, divide-by-2, наш вектор TIMER_VECTOR.
    ///
    /// Порядок по Intel SDM: LVT (маска+вектор+режим) → divide → initial count.
    /// Стартуем таймер под маской, затем снимаем маску — чтобы между записями
    /// не прилетел тик с наполовину настроенным вектором.
    pub fn setup_timer() {
        // SAFETY: программирование LAPIC в CPL 0; прерывания в этот момент
        // ещё выключены, гонки нет.
        unsafe {
            // 1. LVT: вектор TIMER_VECTOR, periodic (bits 17:18 = 01), masked.
            //    bit 16 = mask, 0x20000 = bit 17 (periodic).
            write_lapic32(0x320, 0x10000 | 0x20000 | TIMER_VECTOR as u32);
            // 2. Divide register: 0 = divide by 2.
            write_lapic32(0x3E0, 0x0);
            // 3. Начальный счёт — запускает таймер (под маской).
            //    ~1M тиков при divide-by-2 даёт период порядка десятков мс.
            write_lapic32(0x380, TIMER_INITIAL_COUNT);
            // 4. Снимаем маску — теперь тики доставляются на TIMER_VECTOR.
            write_lapic32(0x320, 0x20000 | TIMER_VECTOR as u32);
        }
    }
}

/// Публичный wrapper для диагностики APIC из main.rs.
///
/// SAFETY: rdmsr в CPL 0.
pub unsafe fn rdmsr_pub(msr: u32) -> u64 {
    unsafe { rdmsr(msr) }
}

/// Прочитать 32-битный регистр Local APIC по смещению от базового адреса.
///
/// В xAPIC-режиме регистры доступны через MMIO (APIC_BASE + offset).
/// В x2APIC — через MSR (0x800 + offset/0x10); здесь поддержка только xAPIC,
/// для диагностики этого достаточно.
///
/// SAFETY: смещение должно быть валидным регистром LAPIC; функция предполагает
/// xAPIC-режим (MMIO-окно отображено).
pub unsafe fn read_lapic32(offset: u32) -> u32 {
    let base = unsafe { rdmsr(MSR_IA32_APIC_BASE) } & 0xFFFFF000;
    unsafe { core::ptr::read_volatile((base + offset as u64) as *const u32) }
}

/// Записать 32-битный регистр Local APIC по смещению от базового адреса.
///
/// SAFETY: смещение должно быть валидным регистром LAPIC ( запись в чужой
/// регистр сломает контроллер); функция предполагает xAPIC-режим.
pub unsafe fn write_lapic32(offset: u32, value: u32) {
    let base = unsafe { rdmsr(MSR_IA32_APIC_BASE) } & 0xFFFFF000;
    unsafe { core::ptr::write_volatile((base + offset as u64) as *mut u32, value) }
}

/// Прочитать селектор CS — нужен для кадра `iretq` свежей нити.
///
/// SAFETY: чтение селектора в CPL 0, без побочных эффектов.
unsafe fn read_cs() -> u16 {
    let value: u16;
    unsafe {
        core::arch::asm!(
            "mov {value:r}, cs",
            value = out(reg) value,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

/// Прочитать селектор SS — нужен для кадра `iretq` свежей нити.
///
/// SAFETY: чтение селектора в CPL 0, без побочных эффектов.
unsafe fn read_ss() -> u16 {
    let value: u16;
    unsafe {
        core::arch::asm!(
            "mov {value:r}, ss",
            value = out(reg) value,
            options(nomem, nostack, preserves_flags),
        );
    }
    value
}

/// Чтение model-specific register (привилегированная инструкция, CPL 0).
///
/// SAFETY: безопасно в ring 0; MSR должен существовать на данном CPU.
unsafe fn rdmsr(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    core::arch::asm!(
        "rdmsr",
        in("ecx") msr,
        out("eax") low,
        out("edx") high,
        options(nomem, nostack, preserves_flags),
    );
    (low as u64) | ((high as u64) << 32)
}

/// Запись в model-specific register (привилегированная инструкция, CPL 0).
///
/// SAFETY: безопасно в ring 0; MSR должен существовать и поддерживать запись.
unsafe fn wrmsr(msr: u32, value: u64) {
    let low = value as u32;
    let high = (value >> 32) as u32;
    core::arch::asm!(
        "wrmsr",
        in("ecx") msr,
        in("eax") low,
        in("edx") high,
        options(nomem, nostack, preserves_flags),
    );
}
