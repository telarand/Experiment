//! Модуль «Ствол» (Brainstem) — WP-1 «Инстинкты».
//!
//! Ствол — нейрон-надзиратель с наивысшим базовым приоритетом (приоритет
//! выставляется в main.rs при создании потока — это интеграционный шов).
//! Ствол отвечает только за самосохранение системы:
//!
//!   1. [`send_life_pulse`] — рассылка `LifePulse` всем активным нейронам.
//!   2. [`check_watchdog`] — watchdog: поиск нейронов, давно не подававших
//!      признаков жизни (просрочен `last_pulse`).
//!   3. [`restart_neuron`] — рефлекторный рестарт упавшего нейрона
//!      (сброс стека + контекста, переход на `noop_task`).
//!   4. [`emergency_reflex`] — рефлекторная защита от критических ошибок
//!      (заглушка, проводка в IDT отложена до WP-3).
//!
//! Бизнес-логики здесь нет: Ствол не выполняет задачи нейронов, а лишь следит,
//! чтобы они были живы. Планировщик не разгребает эту логику — её вызывает
//! главная петля через [`pulse`] под локами `SCHEDULER` и `DISPATCHER`.

use core::fmt::Write;
use core::ptr;

use crate::ipc::{NeuronId, SignalType, SynapseDispatcher, SynapseMessage};
use crate::scheduler::{LimbicScheduler, Thread, ThreadState};

/// Идентификатор самого Ствола как нейрона: совпадает со слотом планировщика,
/// откуда рассылаются импульсы жизни.
pub const STEM_NEURON_ID: NeuronId = 0;

/// Таймаут heartbeat: сколько тиков нейрон может не обновлять `last_pulse`,
/// прежде чем Ствол сочтёт его упавшим и перезапустит рефлекторно.
pub const HEARTBEAT_TIMEOUT: u64 = 2;

/// Один такт жизни Ствола: рассылает `LifePulse` активным нейронам, затем
/// проверяет их heartbeat'ы и рефлекторно перезапускает упавшие.
///
/// Это основная точка интеграции в main.rs — вызывается в петле импульсов
/// **вместо** удалённого `LimbicScheduler::check_homeostasis`, под локами
/// `SCHEDULER` и `DISPATCHER`:
///
/// ```ignore
/// let mut sched_guard = SCHEDULER.lock();
/// let mut disp_guard = DISPATCHER.lock();
/// if let (Some(s), Some(d)) = (sched_guard.as_mut(), disp_guard.as_mut()) {
///     crate::stem::pulse(s, d, stdout);
/// }
/// ```
///
/// Возвращает число нейронов, перезапущенных watchdog'ом в этом такте.
pub fn pulse(
    scheduler: &mut LimbicScheduler,
    dispatcher: &mut SynapseDispatcher,
    writer: &mut impl Write,
) -> usize {
    send_life_pulse(scheduler, dispatcher);
    check_watchdog(scheduler, writer)
}

/// Рассылка `LifePulse` всем активным (Ready/Running) нейронам.
///
/// Импульс жизни — это heartbeat Ствола: он не содержит данных
/// (`payload = [0; 32]`), а лишь подтверждает, что надзиратель жив и
/// система работает.
/// Приоритет сообщения равен текущему приоритету нейрона-получателя.
///
/// Возвращает число отправленных импульсов. Ошибки переполнения почтового
/// ящика подавляются (как `let _ =` в main.rs) — импульс жизни не должен
/// ронять ядро, даже если нейрон не успевает разбирать почту.
pub fn send_life_pulse(
    scheduler: &mut LimbicScheduler,
    dispatcher: &mut SynapseDispatcher,
) -> usize {
    let mut sent = 0;

    for slot in scheduler.threads.iter() {
        if let Some(thread) = slot.as_ref() {
            let active =
                thread.state == ThreadState::Ready || thread.state == ThreadState::Running;

            if active {
                let msg = SynapseMessage::new(
                    STEM_NEURON_ID,
                    thread.id,
                    SignalType::LifePulse,
                    thread.priority,
                    [0; 32],
                );
                let _ = dispatcher.send(msg);
                sent += 1;
            }
        }
    }

    sent
}

/// Watchdog Ствола: перебирает нейроны и перезапускает те, чей `last_pulse`
/// просрочен свыше [`HEARTBEAT_TIMEOUT`] тиков.
///
/// Завершённые (Terminated) нейроны намеренно пропускаются — их не воскрешают.
/// Диагностика каждого рестарта пишется в UEFI stdout и дублируется в COM1
/// (OVMF), чтобы рестарт можно было подтвердить через `qemu_wait_serial`.
///
/// Возвращает число перезапущенных нейронов.
pub fn check_watchdog(scheduler: &mut LimbicScheduler, writer: &mut impl Write) -> usize {
    // Тики копируем заранее: ниже scheduler mutably заимствуется итератором.
    let ticks = scheduler.global_ticks;
    let mut restarted = 0;

    for slot in scheduler.threads.iter_mut() {
        if let Some(thread) = slot.as_mut() {
            if thread.state == ThreadState::Terminated {
                continue;
            }

            let delta = ticks.saturating_sub(thread.last_pulse);

            if delta > HEARTBEAT_TIMEOUT {
                let _ = writer.write_fmt(format_args!(
                    "Stem: neuron {} restarted (heartbeat timeout, {} ticks)\r\n",
                    thread.id, delta
                ));
                // Намеренно без flush: UEFI ConOut — синхронный протокол, вывод
                // сразу идёт в консольные устройства (OVMF дублирует их в COM1),
                // поэтому qemu_wait_serial видит сообщение немедленно. У
                // core::fmt::Write (единственный trait, реализованный для Output)
                // метода flush и нет — он есть только у std::io::Write.

                restart_neuron(thread, ticks);
                restarted += 1;
            }
        }
    }

    restarted
}

/// Рефлекторный рестарт нейрона: полный сброс состояния потока, чтобы ядро
/// продолжило работу даже после отказа (зависания, переполнения стека).
///
/// Имитирует старт потока с чистого листа:
///   - стек сбрасывается и выкладывается стартовым кадром как в
///     `Thread::new`: точка входа нейрона + трамплин `thread_exit` сверху;
///   - контекст обнуляется (`rflags: 0` и все регистры в 0);
///   - поток переходит в `Ready`, обновляется `last_pulse`,
///     приоритет возвращается к базовому.
///
/// Перезапуск идёт на реальную точку входа нейрона, а не в холостой режим:
/// после рестарта нейрон должен снова выполнить свою функцию и затем
/// корректно уснуть через `thread_exit` (так и живёт ритм «пульс → отдых →
/// рестарт»). Уйти в `noop_task` нельзя — это бесконечный цикл, который
/// никогда не вернёт управление планировщику.
///
/// Правила из CONTEXT §5/§6 (соблюдены):
///   - рестарт-кадр выровнен так, что итоговое смещение стека кратно 16;
///   - `rflags: 0` — флаг IF выключен (прерывания всё ещё отключены до WP-3).
pub fn restart_neuron(thread: &mut Thread, ticks: u64) {
    // Реальная точка входа нейрона: рестарт повторяет его функцию.
    let reset_entry = thread.entry_point;
    let stack_bottom = thread.stack.as_ptr() as usize;
    let stack_len = thread.stack.len();

    // Рестарт-кадр, идентичный Thread::new: switch_context делает
    // `mov rsp, [ctx.rsp]; ret` — выталкивает точку входа, а её `ret`
    // уходит в трамплин завершения.
    let mut sp = (stack_bottom + stack_len) & !0xF;
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, crate::thread_exit as *const () as usize) };
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, reset_entry) };

    // Сброс контекста: нейрон стартует с чистого состояния процессора.
    thread.context.rsp = sp;
    thread.context.rbp = 0;
    thread.context.rbx = 0;
    thread.context.rdi = 0;
    thread.context.rsi = 0;
    thread.context.r12 = 0;
    thread.context.r13 = 0;
    thread.context.r14 = 0;
    thread.context.r15 = 0;
    thread.context.rflags = 0;

    thread.state = ThreadState::Ready;
    thread.last_pulse = ticks;
    thread.priority = thread.base_priority;
}

/// Рефлекторная защита Ствола — демпфер критических ошибок (task 5 WP-1).
///
/// Назначение: купировать stack overflow / page fault отказавшего нейрона
/// без остановки ядра — не давать отказу превратиться в Triple Fault и
/// перезагрузку машины.
///
/// ⚠️ ПРОВОДКА ОТЛОЖЕНА ДО WP-3: обработчик определён, но НЕ подключён к IDT.
/// Блокер #6 (CONTEXT §5): `extern "x86-interrupt"` ABI конфликтует с
/// сегментами UEFI (CS/SS) — мгновенный Triple Fault. До появления
/// собственного ассемблерного трамплина (WP-3) вызывать эту функцию некому:
/// она не регистрируется в IDT и не должна вызываться вручную.
///
/// Заглушка: WP-3 наполнит тело реальным купированием (определение
/// отказавшего нейрона и рестарт через [`restart_neuron`]). Сейчас —
/// безопасное ожидание, чтобы при случайном вызове не было runaway-поведения.
#[allow(dead_code)]
pub extern "C" fn emergency_reflex() {
    loop {
        core::hint::spin_loop();
    }
}
