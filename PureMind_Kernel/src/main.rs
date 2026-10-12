#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

use core::arch::global_asm;

global_asm!(
    ".section .text",
    ".global switch_context",
    "switch_context:",
    "    // Цель x86_64-unknown-uefi на Windows компилируется под MSVC ABI:",
    "    // целочисленные аргументы идут в rcx, rdx (не rdi/rsi, как в SysV).",
    "    // rcx = указатель на старый ThreadContext, rdx = на новый.",
    "    //",
    "    // Сохраняем флаги процессора (включая IF) — критично для UEFI.",
    "    pushfq",
    "    pop rax",
    "    // Сохраняем callee-saved регистры MSVC ABI в старый контекст",
    "    // (rdi/rsi — callee-saved на Windows, их тоже надо тащить).",
    "    mov [rcx + 8], rbp",
    "    mov [rcx + 16], rbx",
    "    mov [rcx + 24], rdi",
    "    mov [rcx + 32], rsi",
    "    mov [rcx + 40], r12",
    "    mov [rcx + 48], r13",
    "    mov [rcx + 56], r14",
    "    mov [rcx + 64], r15",
    "    mov [rcx + 72], rax",   // rflags
    "    mov [rcx], rsp",
    "    // Загружаем регистры из нового контекста",
    "    mov rsp, [rdx]",
    "    mov rbp, [rdx + 8]",
    "    mov rbx, [rdx + 16]",
    "    mov rdi, [rdx + 24]",
    "    mov rsi, [rdx + 32]",
    "    mov r12, [rdx + 40]",
    "    mov r13, [rdx + 48]",
    "    mov r14, [rdx + 56]",
    "    mov r15, [rdx + 64]",
    "    mov rax, [rdx + 72]",   // rflags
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
    fn switch_context(old: *mut crate::scheduler::ThreadContext, new: *const crate::scheduler::ThreadContext);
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

/// Трамплин завершения задачи нейрона.
///
/// Любая задача (`stem_task`, `thalamus_task`, ...) — обычная функция: отработав,
/// она делает `ret`. Адрес этого трамплина лежит на стеке нейрона прямо под
/// точкой входа (см. `Thread::new`), поэтому `ret` из задачи приходит сюда,
/// а не в мусор стека.
///
/// Переводит нить в `Sleeping` (ее поднимет watchdog Ствола, когда придёт
/// время — так получается ритм «пульс → отдых → рестарт»), выбирает следующую
/// готовую нить и переключается на неё. Если готовых нейронов не осталось,
/// управление возвращается в главную нить.
///
/// Лок `SCHEDULER` отпускается до `switch_context` по той же причине, что и в
/// `LimbicScheduler::schedule`: задачи нейронов сами берут этот лок.
pub extern "C" fn thread_exit() {
    unsafe {
        // Идентификатор только что отработавшей нити и её контекст — в него
        // switch_context сложит текущие регистры (нить засыпает, содержимое
        // всё равно будет сброшено при рестарте).
        let mut scratch: *mut crate::scheduler::ThreadContext = core::ptr::null_mut();
        let mut next_ctx: Option<crate::scheduler::ThreadContext> = None;

        {
            let mut guard = SCHEDULER.lock();
            let sched = guard.as_mut().expect("scheduler not initialized");
            let exiting = sched.current_thread;

            if exiting != crate::scheduler::MAIN_THREAD {
                if let Some(t) = sched.threads[exiting].as_mut() {
                    t.state = ThreadState::Sleeping;
                    t.last_pulse = sched.global_ticks;
                }
                scratch = core::ptr::addr_of_mut!(
                    sched.threads[exiting].as_mut().unwrap().context
                );
            }

            match sched.pick_next_thread() {
                Some(nid) => {
                    sched.current_thread = nid;
                    if let Some(nt) = sched.threads[nid].as_mut() {
                        nt.state = ThreadState::Running;
                    }
                    next_ctx = Some(sched.threads[nid].as_ref().unwrap().context);
                }
                None => {
                    sched.current_thread = crate::scheduler::MAIN_THREAD;
                    next_ctx = Some(crate::scheduler::MAIN_CTX);
                }
            }
        }

        if let Some(next) = next_ctx {
            if !scratch.is_null() {
                crate::switch_context(scratch, &next);
            }
        }
        // Сюда switch_context вернуться не должен: он переключает стек.
        loop {
            core::hint::spin_loop();
        }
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
                // Переключение на нейроны. schedule() сам берёт и отпускает
                // лок SCHEDULER — вызываем его без захваченного лока.
                crate::scheduler::LimbicScheduler::schedule();
            }
        }

        // Если нейроны действительно выполнялись, таламус и кора укрепили
        // свои синапсы — это видимая проверка того, что переключение
        // контекста работает, а не просто крутится главная нить.
        let (w01, w12) = {
            let syn = SYNAPSES.lock();
            (syn[0].weight, syn[1].weight)
        };
        let _ = stdout.write_fmt(format_args!(
            "Learning test complete. Synapse weights: stem->thalamus={}, thalamus->cortex={}\r\n",
            w01, w12
        ));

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
