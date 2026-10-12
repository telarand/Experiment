#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

use core::arch::global_asm;

global_asm!(
    ".section .text",
    ".global switch_context",
    "switch_context:",
    "    // Сохраняем флаги процессора (включая IF) — критично для UEFI",
    "    pushfq",
    "    pop rax",
    "    // Сохраняем регистры в структуру (rdi - указатель на старый контекст)",
    "    mov [rdi + 8], rbp",
    "    mov [rdi + 16], rbx",
    "    mov [rdi + 24], r12",
    "    mov [rdi + 32], r13",
    "    mov [rdi + 40], r14",
    "    mov [rdi + 48], r15",
    "    mov [rdi + 56], rax",   // rflags
    "    mov [rdi], rsp",
    "    // Загружаем регистры из структуры (rsi - указатель на новый контекст)",
    "    mov rsp, [rsi]",
    "    mov rbp, [rsi + 8]",
    "    mov rbx, [rsi + 16]",
    "    mov r12, [rsi + 24]",
    "    mov r13, [rsi + 32]",
    "    mov r14, [rsi + 40]",
    "    mov r15, [rsi + 48]",
    "    mov rax, [rsi + 56]",   // rflags
    "    push rax",
    "    popfq",
    "    ret"
);

mod ipc;
mod scheduler;
mod interrupts;
mod stem;
mod allocator;

use uefi::prelude::*;
use core::fmt::Write;
use crate::ipc::{SynapseDispatcher, SynapseMessage, SignalType, SynapseWeight};
use crate::scheduler::{LimbicScheduler, Thread, ThreadState};

extern "C" {
    fn switch_context(old_rsp: *mut usize, new_rsp: *const crate::scheduler::ThreadContext);
}

// Глобальный планировщик и диспетчер для доступа из задач.
// spin::Mutex вместо static mut: безопасно при вытеснении (нет UB через &mut static).
static SCHEDULER: spin::Mutex<Option<LimbicScheduler>> = spin::Mutex::new(None);
static DISPATCHER: spin::Mutex<Option<SynapseDispatcher>> = spin::Mutex::new(None);
// Память синапсов (связи между отделами)
static SYNAPSES: spin::Mutex<[SynapseWeight; 4]> = spin::Mutex::new([
    SynapseWeight::new(0, 1), // Ствол -> Таламус
    SynapseWeight::new(1, 2), // Таламус -> Кора
    SynapseWeight::new(0, 0), // Заглушки
    SynapseWeight::new(0, 0),
]);

pub extern "C" fn noop_task() {
    loop {
        core::hint::spin_loop();
    }
}

#[entry]
fn main(_image_handle: Handle, mut system_table: SystemTable<Boot>) -> Status {
    uefi_services::init(&mut system_table).unwrap();

    let stdout = system_table.stdout();
    let _ = stdout.clear();
    let _ = stdout.write_fmt(format_args!("Hello, Pure Mind OS! (UEFI Mode)\r\n"));
    let _ = stdout.write_fmt(format_args!("Kernel successfully awake.\r\n"));

    let _ = stdout.write_fmt(format_args!("Initializing Plasticity System...\r\n"));

    // Стеки нейронов — из аллокатора WP-2 (динамические, с учётом владельца).
    // Заменяют статические STACK_*: снимают warning static_mut_refs и дают
    // Стволу программную изоляцию регионов (allocator::regions_of).
    let stack_stem = crate::allocator::allocate_stack_for(4096, "stem");
    let stack_thalamus = crate::allocator::allocate_stack_for(4096, "thalamus");
    let stack_cortex = crate::allocator::allocate_stack_for(4096, "cortex");

    // Аллокатор не паникует — при исчерпании кучи откажем и остановим ядро.
    let (stack_stem, stack_thalamus, stack_cortex) = match (stack_stem, stack_thalamus, stack_cortex) {
        (Some(a), Some(b), Some(c)) => (a, b, c),
        _ => {
            let _ = stdout.write_fmt(format_args!("FATAL: cannot allocate neuron stacks\r\n"));
            let (used, total) = crate::allocator::heap_status();
            let _ = stdout.write_fmt(format_args!("heap {}/{} slots used\r\n", used, total));
            loop {}
        }
    };

    // WP-3: полная 256-векторная IDT + маскировка 8259 (таймер — LAPIC на 0x20).
    crate::interrupts::InterruptManager::init();

    *DISPATCHER.lock() = Some(SynapseDispatcher::new());

    let mut sched = LimbicScheduler::new();

        // --- ФУНКЦИОНАЛЬНЫЕ ОТДЕЛЫ МОЗГА ---

        // 1. Ствол (Stem) - Генерирует импульсы
        extern "C" fn stem_task() {
            if let Some(disp) = DISPATCHER.lock().as_mut() {
                let msg = SynapseMessage::new(0, 1, SignalType::LifePulse, 20, [0xAA; 32]);
                let _ = disp.send(msg);
            }
        }

        // 2. Таламус (Thalamus) - Обучаемый фильтр
        extern "C" fn thalamus_task() {
            if let Some(disp) = DISPATCHER.lock().as_mut() {
                if let Some(msg) = disp.receive(1) {
                    if msg.signal_type == SignalType::LifePulse {
                        // ОБУЧЕНИЕ: Укрепляем синапс Ствол -> Таламус
                        SYNAPSES.lock()[0].strengthen();

                        // Рассчитываем приоритет на основе веса синапса
                        let dynamic_priority = 10 + SYNAPSES.lock()[0].weight;

                        if let Some(s) = SCHEDULER.lock().as_mut() {
                            s.wake_up(2);
                        }

                        let gate_msg = SynapseMessage::new(1, 2, SignalType::ThalamicGate, dynamic_priority, [0xBB; 32]);
                        let _ = disp.send(gate_msg);
                    }
                }
            }
        }

        // 3. Кора (Cortex) - Обрабатывает сигнал
        extern "C" fn cortex_task() {
            if let Some(disp) = DISPATCHER.lock().as_mut() {
                if let Some(msg) = disp.receive(2) {
                    if msg.signal_type == SignalType::ThalamicGate {
                        // ОБУЧЕНИЕ: Укрепляем синапс Таламус -> Кора
                        SYNAPSES.lock()[1].strengthen();
                    }
                }
            }
            if let Some(s) = SCHEDULER.lock().as_mut() {
                s.sleep(2);
            }
        }

        // Стеки получены из аллокатора как &'static mut [u8] — unsafe не нужен.
        let t_stem = Thread::new(0, stack_stem, 30, stem_task as *const () as usize);
        let t_thalamus = Thread::new(1, stack_thalamus, 20, thalamus_task as *const () as usize);
        let mut t_cortex = Thread::new(2, stack_cortex, 10, cortex_task as *const () as usize);

        t_cortex.state = ThreadState::Sleeping;

        let _ = sched.add_thread(t_stem);
        let _ = sched.add_thread(t_thalamus);
        let _ = sched.add_thread(t_cortex);

        *SCHEDULER.lock() = Some(sched);

        let mut current_rsp = 0usize;
        let _ = stdout.write_fmt(format_args!("Plasticity Circuit active: Learning enabled.\r\n"));

        // Запускаем серию импульсов для имитации обучения
        for i in 0..10 {
            let _ = stdout.write_fmt(format_args!("Pulse iteration {}: \r\n", i));
            // unsafe: schedule() вызывает switch_context — ручное переключение контекста
            unsafe {
                // Ствол: рассылка LifePulse + watchdog (рефлекторный рестарт упавших
                // нейронов). Оба глобала лочатся в своём блоке, чтобы schedule()
                // ниже не вызывался под чужим локом.
                {
                    let mut sched_guard = SCHEDULER.lock();
                    let mut disp_guard = DISPATCHER.lock();
                    if let (Some(s), Some(d)) = (sched_guard.as_mut(), disp_guard.as_mut()) {
                        crate::stem::pulse(s, d, &mut *stdout);
                    }
                }
                if let Some(s) = SCHEDULER.lock().as_mut() {
                    s.schedule(&mut current_rsp);
                }
            }
        }

        let _ = stdout.write_fmt(format_args!("Learning test complete. Returned to main.\r\n"));

    let _ = stdout.write_fmt(format_args!("Plasticity Test Finished.\r\n"));

    // WP-3 шаг 1-2: включаем прерывания. Если гипотеза research spike верна,
    // ядро не падает (полная IDT, all-present). Затем выводим счётчик тиков
    // таймера — он должен расти.
    //
    // Диагностика LAPIC: APIC_BASE (MSR 0x1B) + timer registers (MMIO).
    let apic_base = unsafe { crate::interrupts::rdmsr_pub(0x1B) };
    let _ = stdout.write_fmt(format_args!(
        "APIC_BASE = {:#x} (EXTD={})\r\n",
        apic_base,
        apic_base & (1 << 10) != 0
    ));
    crate::interrupts::InterruptManager::enable();
    let _ = stdout.write_fmt(format_args!("Interrupts enabled. Waiting for timer ticks...\r\n"));
    // OVMF оставил LAPIC-таймер замаскированным (LVT=0x30005: vec=0x05,
    // mask=1, IC=0xFFFFFFFF) — тик не доставляется. Перепрограммируем
    // на вектор 0x20, periodic, unmasked.
    crate::interrupts::InterruptManager::setup_timer();
    let _ = stdout.write_fmt(format_args!("LAPIC timer programmed (vec 0x20, periodic).\r\n"));
    // Диагностика доставки: почему тик не приходит? Снимем ключевые
    // регистры LAPIC: SVR (bit 8 = global enable), TPR (порог приоритета),
    // LVT timer (vector + mask + mode), divide, initial count.
    {
        let svr = unsafe { crate::interrupts::read_lapic32(0xF0) };
        let tpr = unsafe { crate::interrupts::read_lapic32(0x80) };
        let lvt = unsafe { crate::interrupts::read_lapic32(0x320) };
        let div = unsafe { crate::interrupts::read_lapic32(0x3E0) };
        let init_cnt = unsafe { crate::interrupts::read_lapic32(0x380) };
        let _ = stdout.write_fmt(format_args!(
            "LAPIC: SVR={:#x} (EN={}) TPR={:#x} LVT={:#x} (vec={:#x} mask={}) DIV={:#x} IC={:#x}\r\n",
            svr, svr & (1 << 8) != 0, tpr, lvt, lvt & 0xFF, lvt & (1 << 16) != 0, div, init_cnt
        ));
    }
    // LAPIC-таймер OVMF считает медленнее ожидаемых 10 мс — ждём подольше:
    // 15 итераций по ~2M циклов ожидания.
    for _wait in 0..15 {
        let mut spin = 0u64;
        while spin < 2_000_000 {
            core::hint::spin_loop();
            spin += 1;
        }
        // Состояние LAPIC-таймера: current count (0xFEE00390) и IRR вектора 0x20.
        let lapic_cur = unsafe { crate::interrupts::read_lapic32(0x390) };
        let irr_vec32 = unsafe { crate::interrupts::read_lapic32(0x200 + (0x20 / 32) * 0x10) };
        // ISR вектора 0x20 (0x100): если бит залип — EOI не отработал.
        let isr_vec32 = unsafe { crate::interrupts::read_lapic32(0x100 + (0x20 / 32) * 0x10) };
        let _ = stdout.write_fmt(format_args!(
            "ticks = {}, lapic_cur = {:#x}, irr32 = {:#x}, isr32 = {:#x}\r\n",
            crate::interrupts::ticks(),
            lapic_cur,
            irr_vec32,
            isr_vec32
        ));
    }

    loop {}
}
