#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

use core::arch::global_asm;

global_asm!(
    ".section .text",
    ".global switch_context",
    "switch_context:",
    "    // Сохраняем регистры в структуру (rdi - указатель на старый контекст)",
    "    mov [rdi + 8], rbp",
    "    mov [rdi + 16], rbx",
    "    mov [rdi + 24], r12",
    "    mov [rdi + 32], r13",
    "    mov [rdi + 40], r14",
    "    mov [rdi + 48], r15",
    "    mov [rdi], rsp",
    "    // Загружаем регистры из структуры (rsi - указатель на новый контекст)",
    "    mov rsp, [rsi]",
    "    mov rbp, [rsi + 8]",
    "    mov rbx, [rsi + 16]",
    "    mov r12, [rsi + 24]",
    "    mov r13, [rsi + 32]",
    "    mov r14, [rsi + 40]",
    "    mov r15, [rsi + 48]",
    "    ret"
);

mod ipc;
mod scheduler;
mod interrupts;

use uefi::prelude::*;
use core::fmt::Write;
use crate::ipc::{SynapseDispatcher, SynapseMessage, SignalType, SynapseWeight};
use crate::scheduler::{LimbicScheduler, Thread, ThreadState};

extern "C" {
    fn switch_context(old_rsp: *mut usize, new_rsp: *const crate::scheduler::ThreadContext);
}

// Глобальный планировщик и диспетчер для доступа из задач
static mut SCHEDULER: Option<LimbicScheduler> = None;
static mut DISPATCHER: Option<SynapseDispatcher> = None;
// Память синапсов (связи между отделами)
static mut SYNAPSES: [SynapseWeight; 4] = [
    SynapseWeight::new(0, 1), // Ствол -> Таламус
    SynapseWeight::new(1, 2), // Таламус -> Кора
    SynapseWeight::new(0, 0), // Заглушки
    SynapseWeight::new(0, 0),
];

pub extern "C" fn noop_task() {
    loop {
        core::hint::spin_loop();
    }
}

#[entry]
fn main(_image_handle: Handle, mut system_table: SystemTable<Boot>) -> Status {
    uefi_services::init(&mut system_table).unwrap();

    let stdout = system_table.stdout();
    stdout.clear();
    let _ = stdout.write_fmt(format_args!("Hello, Pure Mind OS! (UEFI Mode)\r\n"));
    let _ = stdout.write_fmt(format_args!("Kernel successfully awake.\r\n"));

    let _ = stdout.write_fmt(format_args!("Initializing Plasticity System...\r\n"));

    // Стек для рабочих потоков
    static mut STACK_STEM: [u8; 4096] = [0; 4096];
    static mut STACK_THALAMUS: [u8; 4096] = [0; 4096];
    static mut STACK_CORTEX: [u8; 4096] = [0; 4096];

    unsafe {
        // ВРЕМЕННО ОТКЛЮЧЕНО для локализации Triple Fault.
        // Проверяем, падает ли система просто при настройке PIT или только при активации IDT.
        // crate::interrupts::InterruptManager::init();
        crate::interrupts::InterruptManager::init_pit(100);
        // crate::interrupts::InterruptManager::enable();

        DISPATCHER = Some(SynapseDispatcher::new());

        let mut sched = LimbicScheduler::new();

        // --- ФУНКЦИОНАЛЬНЫЕ ОТДЕЛЫ МОЗГА ---

        // 1. Ствол (Stem) - Генерирует импульсы
        extern "C" fn stem_task() {
            unsafe {
                if let Some(disp) = DISPATCHER.as_mut() {
                    let msg = SynapseMessage::new(0, 1, SignalType::LifePulse, 20, [0xAA; 32]);
                    let _ = disp.send(msg);
                }
            }
        }

        // 2. Таламус (Thalamus) - Обучаемый фильтр
        extern "C" fn thalamus_task() {
            unsafe {
                if let Some(disp) = DISPATCHER.as_mut() {
                    if let Some(msg) = disp.receive(1) {
                        if msg.signal_type == SignalType::LifePulse {
                            // ОБУЧЕНИЕ: Укрепляем синапс Ствол -> Таламус
                            SYNAPSES[0].strengthen();

                            // Рассчитываем приоритет на основе веса синапса
                            let dynamic_priority = 10 + SYNAPSES[0].weight;

                            if let Some(s) = SCHEDULER.as_mut() {
                                s.wake_up(2);
                            }

                            let gate_msg = SynapseMessage::new(1, 2, SignalType::ThalamicGate, dynamic_priority, [0xBB; 32]);
                            let _ = disp.send(gate_msg);
                        }
                    }
                }
            }
        }

        // 3. Кора (Cortex) - Обрабатывает сигнал
        extern "C" fn cortex_task() {
            unsafe {
                if let Some(disp) = DISPATCHER.as_mut() {
                    if let Some(msg) = disp.receive(2) {
                        if msg.signal_type == SignalType::ThalamicGate {
                            // ОБУЧЕНИЕ: Укрепляем синапс Таламус -> Кора
                            SYNAPSES[1].strengthen();
                        }
                    }
                }
                if let Some(s) = SCHEDULER.as_mut() {
                    s.sleep(2);
                }
            }
        }

        let t_stem = Thread::new(0, &mut STACK_STEM, 30, stem_task as usize);
        let t_thalamus = Thread::new(1, &mut STACK_THALAMUS, 20, thalamus_task as usize);
        let mut t_cortex = Thread::new(2, &mut STACK_CORTEX, 10, cortex_task as usize);

        t_cortex.state = ThreadState::Sleeping;

        let _ = sched.add_thread(t_stem);
        let _ = sched.add_thread(t_thalamus);
        let _ = sched.add_thread(t_cortex);

        SCHEDULER = Some(sched);

        let mut current_rsp = 0usize;
        let _ = stdout.write_fmt(format_args!("Plasticity Circuit active: Learning enabled.\r\n"));

        // Запускаем серию импульсов для имитации обучения
        for i in 0..10 {
            let _ = stdout.write_fmt(format_args!("Pulse iteration {}: \r\n", i));
            if let Some(s) = SCHEDULER.as_mut() {
                s.check_homeostasis();
                s.schedule(&mut current_rsp);
            }
        }

        let _ = stdout.write_fmt(format_args!("Learning test complete. Returned to main.\r\n"));
    }

    let _ = stdout.write_fmt(format_args!("Plasticity Test Finished.\r\n"));

    loop {}
}
