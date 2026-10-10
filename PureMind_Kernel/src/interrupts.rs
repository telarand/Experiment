//! Модуль управления прерываниями Pure Mind OS
//! Реализует IDT, настройку таймера PIT и базовую обработку исключений.

use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

/// Определение таблицы IDT
/// static mut обосновано: InterruptDescriptorTable::load() требует
/// &'static mut — регистрирует указатель IDTR навсегда. spin::Mutex здесь
/// не подходит (guard не живёт достаточно долго). Будет переработано в WP-3.
pub static mut IDT: InterruptDescriptorTable = InterruptDescriptorTable::new();

/// Менеджер прерываний
pub struct InterruptManager;

impl InterruptManager {
    /// Инициализация IDT и загрузка её в процессор
    pub fn init() {
        unsafe {
            // Регистрируем обработчик Page Fault для диагностики
            IDT.page_fault.set_handler_fn(page_fault_handler);

            // Загружаем IDT в процессор
            IDT.load();
        }
    }

    /// Настройка таймера PIT (Programmable Interval Timer)
    pub fn init_pit(hz: u32) {
        let divisor = 1_193_182 / hz;
        
        unsafe {
            core::arch::asm!("out 0x43, al", in("al") 0x36u8);
            core::arch::asm!("out 0x40, al", in("al") (divisor & 0xFF) as u8);
            core::arch::asm!("out 0x40, al", in("al") ((divisor >> 8) & 0xFF) as u8);
        }
    }

    pub fn enable() {
        unsafe { core::arch::asm!("sti"); }
    }
}

/// Обработчик Page Fault
pub extern "x86-interrupt" fn page_fault_handler(
    _stack_frame: InterruptStackFrame,
    _error_code: PageFaultErrorCode,
) {
    loop { core::hint::spin_loop(); }
}

/// Обработчик таймера (заглушка до настройки маппинга IRQ)
pub extern "x86-interrupt" fn timer_interrupt_handler(_stack_frame: InterruptStackFrame) {
    if let Some(s) = crate::SCHEDULER.lock().as_mut() {
        s.global_ticks += 1;
    }
    unsafe {
        core::arch::asm!("out 0x20, al", in("al") 0x20u8);
    }
}
