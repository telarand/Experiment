#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

use core::arch::global_asm;

// ─────────────────────────────────────────────────────────────────────────────
// Универсальный переключатель контекста (WP-3, шаг 3).
//
// Точка входа — аппаратное прерывание таймера (вектор 0x20) или программное
// прерывание `int 0x40` (кооперативная уступка). В обоих случаях процессор
// кладёт на стек ТЕКУЩЕЙ нити кадр iretq: [RIP][CS][RFLAGS][RSP][SS].
//
// Трамплин:
//   1. сохраняет 15 GP-регистров на тот же стек (полный контекст —
//      вытеснение может прийти в любой момент функции, caller-saved
//      регистры тоже нужны);
//   2. запоминает указатель блока в rbx и выравнивает стек для вызова
//      Rust-функций (`and rsp, ~0xF`);
//   3. для таймера: `on_timer_tick` (TICKS++ + EOI);
//   4. вызывает `timer_preempt(old_ptr)` — она возвращает указатель блока
//      следующей нити;
//   5. `mov rsp, rax` — переключение стека, и `pop` + `iretq` в новую нить.
//
// Кадр свежей нити строит `scheduler::build_start_frame` — формат тот же,
// что и оставшийся после реального прерывания. Поэтому кооперативный и
// вытесняющий пути — один механизм.
//
// ⚠️ Цель x86_64-unknown-uefi на Windows — MSVC ABI: первый аргумент идёт в
// rcx, возврат — в rax. Аргументы читает сам ассемблер, путаница с SysV
// (rdi/rsi) гарантированно роняла ядро (см. CONTEXT §4).
// ─────────────────────────────────────────────────────────────────────────────
global_asm!(
    ".section .text",
    ".global timer_handler_asm",
    "timer_handler_asm:",
    "    push rax",
    "    push rcx",
    "    push rdx",
    "    push rbp",
    "    push rbx",
    "    push rdi",
    "    push rsi",
    "    push r8",
    "    push r9",
    "    push r10",
    "    push r11",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    mov rbx, rsp",          // rbx → блок сохранённых регистров
    "    and rsp, ~0xF",         // выравнивание стека под вызов Rust
    "    call {tick}",           // TICKS++ + EOI (только для аппаратного тика)
    "    jmp preempt_common",

    ".global yield_handler_asm",
    "yield_handler_asm:",
    "    push rax",
    "    push rcx",
    "    push rdx",
    "    push rbp",
    "    push rbx",
    "    push rdi",
    "    push rsi",
    "    push r8",
    "    push r9",
    "    push r10",
    "    push r11",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    mov rbx, rsp",
    "    and rsp, ~0xF",
    // Программное прерывание: EOI не нужен — прерывание не аппаратное.
    "    jmp preempt_common",

    "preempt_common:",
    "    mov rcx, rbx",          // MSVC ABI: первый аргумент — rcx
    "    call {preempt}",        // → rax = указатель блока новой нити
    "    mov rsp, rax",          // переключение стека на новую нить
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop r11",
    "    pop r10",
    "    pop r9",
    "    pop r8",
    "    pop rsi",
    "    pop rdi",
    "    pop rbx",
    "    pop rbp",
    "    pop rdx",
    "    pop rcx",
    "    pop rax",
    "    iretq",
    tick = sym crate::interrupts::on_timer_tick,
    preempt = sym crate::scheduler::timer_preempt,
);

mod ipc;
mod scheduler;
mod interrupts;
mod stem;
mod allocator;
mod console;
mod efi;
mod paging;
mod gdt;
mod sensors;

use crate::console::UartWriter;
use core::fmt::Write;
use crate::ipc::{SynapseDispatcher, SynapseMessage, SignalType, SynapseWeight};
use crate::scheduler::{LimbicScheduler, Thread, ThreadState};

// Глобальный планировщик и диспетчер для доступа из задач.
// spin::Mutex вместо static mut: безопасно при вытеснении (нет UB через &mut static).
static SCHEDULER: spin::Mutex<Option<LimbicScheduler>> = spin::Mutex::new(None);
static DISPATCHER: spin::Mutex<Option<SynapseDispatcher>> = spin::Mutex::new(None);
// Память синапсов (связи между отделами)
// WP-9: каждый орган чувств имеет **свой** сенсорный путь — пара
// «орган→Таламус» + «Таламус→Кора». Таламус маршрутизирует по source_id
// входящего Data-сообщения (3=COM1, 4=клавиатура, 5=диск, 6=сеть), Кора — по
// payload[1] гейта. Так Кора видит, какой именно орган сработал.
// WP-10: добавлен четвёртый орган чувств — сеть (e1000), пара [8]/[9].
// WP-12: добавлен путь host-Коры (отдельный от сенсорного сетевого):
// [10] host-Кора -> Таламус, [11] Таламус -> Кора (cortex-путь).
static SYNAPSES: spin::Mutex<[SynapseWeight; 12]> = spin::Mutex::new([
    SynapseWeight::new(0, 1), // [0] Ствол -> Таламус
    SynapseWeight::new(1, 2), // [1] Таламус -> Кора (heartbeat)
    SynapseWeight::new(3, 1), // [2] WP-5: COM1-сенсор -> Таламус
    SynapseWeight::new(1, 2), // [3] WP-5: Таламус -> Кора (COM1-путь)
    SynapseWeight::new(4, 1), // [4] WP-9: Клавиатура -> Таламус
    SynapseWeight::new(1, 2), // [5] WP-9: Таламус -> Кора (kbd-путь)
    SynapseWeight::new(5, 1), // [6] WP-9: Диск -> Таламус
    SynapseWeight::new(1, 2), // [7] WP-9: Таламус -> Кора (disk-путь)
    SynapseWeight::new(6, 1), // [8] WP-10: Сеть -> Таламус
    SynapseWeight::new(1, 2), // [9] WP-10: Таламус -> Кора (net-путь)
    SynapseWeight::new(6, 1), // [10] WP-12: host-Кора (через сеть) -> Таламус
    SynapseWeight::new(1, 2), // [11] WP-12: Таламус -> Кора (cortex-путь)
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
/// точкой входа (см. `scheduler::build_start_frame`), поэтому `ret` из задачи
/// приходит сюда, а не в мусор стека.
///
/// Переводит нить в `Sleeping` (её поднимет watchdog Ствола, когда придёт
/// время — так получается ритм «пульс → отдых → рестарт»), а затем уступает
/// процессор через тот же трамплин, что и вытеснение — `int 0x40`. Это
/// объединение обязательно: другая нить может быть вытеснена, и её контекст
/// лежит на стеке в формате кадра `iretq`, а не в старом `switch_context`.
///
/// Лок `SCHEDULER` отпускается до `int 0x40` — иначе `try_lock` внутри
/// `timer_preempt` провалится и нить вернётся в вечный цикл ниже.
pub extern "C" fn thread_exit() {
    {
        let mut guard = SCHEDULER.lock();
        if let Some(sched) = guard.as_mut() {
            let exiting = sched.current_thread;
            if exiting != crate::scheduler::MAIN_THREAD {
                if let Some(t) = sched.threads[exiting].as_mut() {
                    t.state = ThreadState::Sleeping;
                    t.last_pulse = sched.global_ticks;

                    // Сохранённый контекст нити указывает на спин-лук прямо за
                    // `int 0x40` — точку, из которой нельзя возобновлять. Если
                    // кого-то разбудит эту нить, кадр перестраивается в
                    // `wake_up` (это безопасно — целевая нить не выполняется).
                    // Здесь тот же вызов был бы багом: `build_start_frame`
                    // пишет в top-168..top-8 — прямо поверх кадра `thread_exit`,
                    // затирая мьютекс-гард и локалы.
                }
            }
        }
    }

    // Уступаем процессор через унифицированный трамплин (вектор 0x40).
    // SAFETY: IDT загружена, вектор 0x40 ведёт в yield_handler_asm.
    unsafe {
        core::arch::asm!("int 0x40");
    }

    // Сюда управление не вернётся: трамплин переключает стек на другую нить.
    // Точка возврата в этой нити будет перестроена при рефлекторном рестарте.
    loop {
        core::hint::spin_loop();
    }
}

#[no_mangle]
pub extern "C" fn efi_main(image_handle: *mut u8, system_table: *mut u8) -> usize {
    unsafe {
        // BootServices-указатель из таблицы системы.
        let bs = crate::efi::boot_services(system_table);

        // UART — I/O-порты, не зависит от Boot Services: печатаем ещё до EBS.
        crate::console::uart_write_str("PureMind: GetMemoryMap -> identity-map -> ExitBootServices\r\n");

        // Handoff с retry: карта памяти могла измениться между GetMemoryMap и
        // ExitBootServices -> прошивка вернёт EFI_INVALID_PARAMETER, повторяем.
        loop {
            let map = crate::efi::get_memory_map(bs);
            crate::console::uart_write_str("PureMind: map key=");
            crate::console::uart_write_dec(map.key as u64);
            crate::console::uart_write_str(" desc_size=");
            crate::console::uart_write_dec(map.descriptor_size as u64);
            crate::console::uart_write_str(" count=");
            crate::console::uart_write_dec(map.descriptor_count as u64);
            crate::console::uart_write_str(" ptr=");
            crate::console::uart_write_dec(map.descriptor_ptr as usize as u64);
            crate::console::uart_write_str("\r\n");
            let pml4_phys = crate::paging::build_identity_map(&map);
            // e1000 BAR0 — прошивка может не отдать PCI MMIO-окно дескриптором
            // карты; читаем из PCI config и вмапливаем явно (uncacheable).
            if let Some(bar0) = crate::sensors::probe_e1000() {
                crate::console::uart_write_str("PureMind: e1000 BAR0=");
                crate::console::uart_write_dec(bar0 as u64);
                crate::console::uart_write_str("\r\n");
                crate::paging::map_mmio_2m(bar0 as u64);
            }
            let status = crate::efi::exit_boot_services(bs, image_handle, map.key);

            if status == crate::efi::EFI_SUCCESS {
                crate::console::uart_write_str("PureMind: ExitBootServices OK, loading own CR3\r\n");
                crate::paging::load_cr3(pml4_phys);
                break;
            }

            if status != crate::efi::EFI_INVALID_PARAMETER {
                crate::console::uart_write_str("PureMind: ExitBootServices status=");
                crate::console::uart_write_dec(status as u64);
                crate::console::uart_write_str("\r\n");
                loop {
                    core::hint::spin_loop();
                }
            }
            // EFI_INVALID_PARAMETER: map key сменился — повторить цикл handoff.
        }

        crate::console::uart_write_str("PureMind: on own page tables (VA==PA)\r\n");
    }

    kernel_main();
    0
}

fn kernel_main() {
    let mut stdout = UartWriter;
    let _ = stdout.clear();
    let _ = stdout.write_fmt(format_args!("Hello, Pure Mind OS! (bare-UEFI loader)\r\n"));
    let _ = stdout.write_fmt(format_args!("Kernel successfully awake.\r\n"));

    let _ = stdout.write_fmt(format_args!("Initializing Plasticity System...\r\n"));

    // Стеки нейронов — из аллокатора WP-2 (динамические, с учётом владельца).
    // Заменяют статические STACK_*: снимают warning static_mut_refs и дают
    // Стволу программную изоляцию регионов (allocator::regions_of).
    let stack_stem = crate::allocator::allocate_stack_for(4096, "stem");
    let stack_thalamus = crate::allocator::allocate_stack_for(4096, "thalamus");
    let stack_cortex = crate::allocator::allocate_stack_for(4096, "cortex");
    // WP-4: стек нейрона-сенсора (COM1). Сенсор стартует в Terminated и
    // пробуждается только после теста обучения — чтобы фазы 1/2 прошли
    // идентично базовому прогону (см. блок wake_up(3) в конце main).
    let stack_sensor = crate::allocator::allocate_stack_for(4096, "sensor");
    // WP-7: стек нейрона-клавиатуры (PS/2, слот 4). Тот же режим старта, что
    // у COM1-сенсора — Terminated до конца теста обучения.
    let stack_kbd = crate::allocator::allocate_stack_for(4096, "kbd");
    // WP-8: стек нейрона-диска (ATA PIO, слот 5). Тот же режим старта, что
    // у двух других органов чувств — Terminated до конца теста обучения.
    let stack_disk = crate::allocator::allocate_stack_for(4096, "disk");
    // WP-10: стек нейрона-сети (e1000, слот 6). Тот же режим старта, что
    // у трёх других органов чувств — Terminated до конца теста обучения.
    let stack_net = crate::allocator::allocate_stack_for(4096, "net");

    // Аллокатор не паникует — при исчерпании кучи откажем и остановим ядро.
    let (stack_stem, stack_thalamus, stack_cortex, stack_sensor, stack_kbd, stack_disk, stack_net) =
        match (stack_stem, stack_thalamus, stack_cortex, stack_sensor, stack_kbd, stack_disk, stack_net) {
            (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f), Some(g)) => (a, b, c, d, e, f, g),
            _ => {
                let _ = stdout.write_fmt(format_args!("FATAL: cannot allocate neuron stacks\r\n"));
                let (used, total) = crate::allocator::heap_status();
                let _ = stdout.write_fmt(format_args!("heap {}/{} slots used\r\n", used, total));
                loop {}
            }
        };

    // WP-18: своя GDT (kernel+user сегменты + TSS). Загружаем ДО IDT —
    // InterruptManager захватит CS/SS уже из нашей GDT для кадров iretq нитей.
    let _selectors = crate::gdt::init();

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

        // 2. Таламус (Thalamus) — обучаемый фильтр-диспетчер (WP-5)
        //
        // Разбирает **всю** почту ящика 1 за один такт (а не одно сообщение):
        // иначе сообщения копились бы до следующего перезапуска нейрона.
        // Приём — коротким блоком под локом DISPATCHER, обработка — снаружи,
        // вложенных локов нет (см. правило в CONTEXT §5: ordering SCHEDULER→
        // DISPATCHER в main, тут наоборот — но timer_preempt использует
        // try_lock, поэтому вытеснение внутри лока не переключает нить).
        extern "C" fn thalamus_task() {
            loop {
                let msg = DISPATCHER
                    .lock()
                    .as_mut()
                    .and_then(|d| d.receive(1));
                let Some(msg) = msg else { break };

                match msg.signal_type {
                    SignalType::LifePulse => {
                        // Импульс жизни от Ствола: укрепляем синапс
                        // Ствол→Таламус и открываем гейт в Кору.
                        // ⚠️ Укрепление — best-effort: нейрон **не ждёт**
                        // лок SYNAPSES, а пропускает один такт обучения,
                        // если мьютекс занят. Таймер защищает от вытеснения
                        // только SCHEDULER (try_lock в timer_preempt), а
                        // SYNAPSES — нет: главную нить можно вытеснить прямо
                        // внутри её `SYNAPSES.lock()`. При этом main не лежит
                        // в массиве `threads` — `pick_next_thread` не видит
                        // его, и крутящийся в `lock()` нейрон навсегда морит
                        // main голодом, пока тот держит синапсы (круговой
                        // deadlock; диагностировано в QEMU на WP-9). Гейт в
                        // Кору уходит в любом случае — контур не ломается,
                        // обучение отстаёт на один такт.
                        let dynamic_priority = if let Some(mut syn) = SYNAPSES.try_lock() {
                            syn[0].strengthen();
                            10 + syn[0].weight
                        } else {
                            10
                        };
                        if let Some(s) = SCHEDULER.lock().as_mut() {
                            s.wake_up(2);
                        }
                        let gate_msg = SynapseMessage::new(
                            1, 2, SignalType::ThalamicGate, dynamic_priority, [0xBB; 32],
                        );
                        let _ = DISPATCHER.lock().as_mut().map(|d| d.send(gate_msg));
                    }
                    SignalType::Data => {
                        // Сенсорный ввод от органа чувств. WP-9: Таламус
                        // **различает источники** — каждый орган чувств имеет
                        // свой сенсорный путь (своя пара синапсов). Маршрутизация
                        // — по `msg.source_id`: 3=COM1, 4=клавиатура, 5=диск,
                        // 6=сеть (WP-10). Кора отличит гейт от heartbeat по
                        // типу сигнала и укрепит синапс именно того органа,
                        // который сработал (id органа передаём в `payload[1]`),
                        // а орган, передавший нулевой байт, отбрасываем как шум.
                        if msg.payload[0] == 0 {
                            continue;
                        }
                        // Индекс сенсорного синапса «орган→Таламус» для
                        // конкретного органа (Кора выберет свой синапс сама —
                        // по id органа в `payload[1]` гейта).
                        let sens_syn = match msg.source_id {
                            crate::sensors::SENSOR_NEURON_ID => 2, // COM1
                            crate::sensors::KBD_NEURON_ID => 4,    // PS/2
                            crate::sensors::DISK_NEURON_ID => 6,   // ATA PIO
                            crate::sensors::NET_NEURON_ID => 8,    // e1000 (WP-10)
                            _ => continue, // неизвестный орган — шум, drop
                        };
                        // Best-effort: то же правило, что и для LifePulse —
                        // нейрон не ждёт SYNAPSES (подробности в комментарии
                        // ветки LifePulse выше).
                        let dynamic_priority = if let Some(mut syn) = SYNAPSES.try_lock() {
                            syn[sens_syn].strengthen();
                            10 + syn[sens_syn].weight
                        } else {
                            10
                        };
                        if let Some(s) = SCHEDULER.lock().as_mut() {
                            s.wake_up(2);
                        }
                        let mut payload = [0u8; 32];
                        payload[0] = msg.payload[0];
                        // WP-9: идентификатор органа-источника для Коры —
                        // по нему Кора выбирает, какой синапс укрепить.
                        payload[1] = msg.source_id as u8;
                        let gate_msg = SynapseMessage::new(
                            1, 2, SignalType::SensoryGate, dynamic_priority, payload,
                        );
                        let _ = DISPATCHER.lock().as_mut().map(|d| d.send(gate_msg));
                    }
                    SignalType::CortexRequest => {
                        // WP-12: запрос от host-Коры (шлюз сети разобрал
                        // кадр 0x88B5 и завернул его в IPC). Это не
                        // сенсорный ввод: payload — произвольные данные
                        // Коры, поэтому фильтр `payload[0] == 0` здесь не
                        // применяется. Путь отдельный — пара [10]/[11],
                        // чтобы не смешивать Кору с сетевым органом чувств.
                        let dynamic_priority = if let Some(mut syn) = SYNAPSES.try_lock() {
                            syn[10].strengthen();
                            10 + syn[10].weight
                        } else {
                            10
                        };
                        if let Some(s) = SCHEDULER.lock().as_mut() {
                            s.wake_up(2);
                        }
                        let gate_msg = SynapseMessage::new(
                            1, 2, SignalType::CortexRequest, dynamic_priority, msg.payload,
                        );
                        let _ = DISPATCHER.lock().as_mut().map(|d| d.send(gate_msg));
                    }
                    SignalType::TaskResult => {
                        // WP-13: результат задачи от host-Коры. Тот же
                        // транспорт, что у запроса, но payload несёт
                        // `task_id` и флаг успеха — Таламус их не
                        // интерпретирует, только доставляет в Кору.
                        let dynamic_priority = if let Some(mut syn) = SYNAPSES.try_lock() {
                            syn[10].strengthen();
                            10 + syn[10].weight
                        } else {
                            10
                        };
                        if let Some(s) = SCHEDULER.lock().as_mut() {
                            s.wake_up(2);
                        }
                        let gate_msg = SynapseMessage::new(
                            1, 2, SignalType::TaskResult, dynamic_priority, msg.payload,
                        );
                        let _ = DISPATCHER.lock().as_mut().map(|d| d.send(gate_msg));
                    }
                    // Шум (Interrupt/SystemRequest/Homeostasis/Emergency и
                    // прочее) — подавляется: Таламус не пускает мусор в Кору.
                    _ => {}
                }
            }
        }

        // 3. Кора (Cortex) - Обрабатывает сигнал
        //
        // Реагирует на сенсорный сигнал иначе, чем на heartbeat: для
        // ThalamicGate укрепляется синапс Таламус→Кора [1], а для
        // SensoryGate — **другой** синапс, сенсорный путь [3].
        extern "C" fn cortex_task() {
            loop {
                let msg = DISPATCHER
                    .lock()
                    .as_mut()
                    .and_then(|d| d.receive(2));
                let Some(msg) = msg else { break };

                match msg.signal_type {
                    SignalType::ThalamicGate => {
                        // ОБУЧЕНИЕ: Укрепляем синапс Таламус -> Кора
                        // Best-effort: нейрон не ждёт лок SYNAPSES —
                        // main, вытесненный внутри своего `SYNAPSES.lock()`,
                        // никогда не получил бы процессор обратно (его нет
                        // среди кандидатов `pick_next_thread`), пока Кора
                        // крутится в lock() (WP-9, диагностировано в QEMU).
                        if let Some(mut syn) = SYNAPSES.try_lock() {
                            syn[1].strengthen();
                        }
                    }
                    SignalType::SensoryGate => {
                        // WP-5: сенсорный сигнал прошёл фильтр Таламуса.
                        // WP-9: Таламус пометил гейт id органа-источника
                        // (`payload[1]`) — Кора укрепляет синапс **того**
                        // органа, который сработал, а не общий сенсорный путь.
                        let gate_syn = match msg.payload[1] {
                            3 => 3, // COM1 (SENSOR_NEURON_ID)
                            4 => 5, // PS/2 (KBD_NEURON_ID)
                            5 => 7, // ATA PIO (DISK_NEURON_ID)
                            6 => 9, // e1000 (NET_NEURON_ID, WP-10)
                            _ => 3, // fallback: COM1-путь (не должно быть)
                        };
                        if let Some(mut syn) = SYNAPSES.try_lock() {
                            syn[gate_syn].strengthen();
                        }
                    }
                    SignalType::CortexRequest => {
                        // WP-12: запрос host-Коры дошёл до Коры через
                        // Таламус — укрепляем cortex-путь [11]. Это
                        // отдельная пара от сенсорного сетевого пути:
                        // запрос Коры — не «орган чувств», а её
                        // собственная линия связи.
                        if let Some(mut syn) = SYNAPSES.try_lock() {
                            syn[11].strengthen();
                        }
                        // WP-12b: обратный канал — отвечаем host-Коре
                        // кадром CortexSignal (эхо запроса). Кадр кладётся
                        // в TX-очередь, а реальную отправку делает net_task
                        // в ближайшем такте (см. e1000_send/TX-дренаж).
                        crate::sensors::send_cortex_signal(&msg.payload);
                    }
                    SignalType::TaskResult => {
                        // WP-13: цикл обучения. payload[0] — task_id,
                        // payload[1] — успех (ненулевой = успех). Успех
                        // укрепляет cortex-путь, провал ослабляет (но не
                        // ниже 1 — связь не рвётся). task_id пока не
                        // адресует отдельный синапс: карта «задача → путь»
                        // появится вместе с системой задач (WP-14).
                        let success = msg.payload[1] != 0;
                        if let Some(mut syn) = SYNAPSES.try_lock() {
                            if success {
                                syn[11].adjust(2);
                            } else {
                                syn[11].adjust(-1);
                            }
                        }
                    }
                    _ => {}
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

        // WP-4: нейрон-сенсор (орган чувств, COM1). Приоритет 15 — ниже
        // Ствола (30) и Таламуса (20), но выше Коры (10): сенсорный ввод
        // важнее фоновой обработки, но не должен перебивать ритм жизни.
        // ⚠️ Стартует в Terminated: watchdog Ствола пропускает только
        // Terminated-нейроны, а Sleeping-сенсор с last_pulse=0 был бы
        // рефлекторно перезапущен во время фаз 1/2 — это нарушило бы
        // базовый прогон обучения. Пробуждение — через wake_up(3) в конце
        // main, после `Plasticity Test Finished`.
        let mut t_sensor = Thread::new(
            3,
            stack_sensor,
            15,
            crate::sensors::sensor_task as *const () as usize,
        );
        t_sensor.state = ThreadState::Terminated;

        // WP-7: нейрон-клавиатура (орган чувств, PS/2, слот 4). Приоритет
        // 15 — тот же, что у COM1-сенсора: оба органа чувств равны по
        // важности, ниже Ствола (30) и Таламуса (20), выше Коры (10).
        // ⚠️ Стартует в Terminated по той же причине, что и COM1-сенсор:
        // watchdog Ствола пропускает только Terminated-нейроны, а
        // Sleeping-нейрон с last_pulse=0 был бы рефлекторно перезапущен
        // во время фаз обучения и сломал бы базовый прогон. Пробуждение —
        // wake_up(4) в конце main, после `Plasticity Test Finished`.
        let mut t_kbd = Thread::new(
            4,
            stack_kbd,
            15,
            crate::sensors::kbd_task as *const () as usize,
        );
        t_kbd.state = ThreadState::Terminated;

        // WP-8: нейрон-диск (орган чувств, ATA PIO, слот 5). Приоритет
        // 15 — тот же, что у COM1-сенсора и клавиатуры: все органы чувств
        // равны по важности, ниже Ствола (30) и Таламуса (20), выше Коры.
        // ⚠️ Стартует в Terminated по той же причине, что и два других
        // органа чувств: watchdog Ствола пропускает только Terminated-нейроны,
        // а Sleeping-нейрон с last_pulse=0 был бы рефлекторно перезапущен
        // во время фаз обучения и сломал бы базовый прогон. Пробуждение —
        // wake_up(5) в конце main, после `Plasticity Test Finished`.
        let mut t_disk = Thread::new(
            5,
            stack_disk,
            15,
            crate::sensors::disk_task as *const () as usize,
        );
        t_disk.state = ThreadState::Terminated;

        // WP-10: нейрон-сеть (орган чувств, e1000, слот 6). Приоритет
        // 15 — тот же, что у остальных органов чувств: все они равны по
        // важности, ниже Ствола (30) и Таламуса (20), выше Коры (10).
        // ⚠️ Стартует в Terminated по той же причине, что и три других
        // органа чувств: watchdog Ствола пропускает только Terminated-нейроны,
        // а Sleeping-нейрон с last_pulse=0 был бы рефлекторно перезапущен
        // во время фаз обучения и сломал бы базовый прогон. Пробуждение —
        // wake_up(6) в конце main, после `Plasticity Test Finished`. Первый
        // такт проинициализирует устройство: PCI-пробинг e1000 и RX-кольцо.
        let mut t_net = Thread::new(
            6,
            stack_net,
            15,
            crate::sensors::net_task as *const () as usize,
        );
        t_net.state = ThreadState::Terminated;

        let _ = sched.add_thread(t_stem);
        let _ = sched.add_thread(t_thalamus);
        let _ = sched.add_thread(t_cortex);
        let _ = sched.add_thread(t_sensor);
        let _ = sched.add_thread(t_kbd);
        let _ = sched.add_thread(t_disk);
        let _ = sched.add_thread(t_net);

        *SCHEDULER.lock() = Some(sched);

        let _ = stdout.write_fmt(format_args!("Plasticity Circuit active: Learning enabled.\r\n"));

        // WP-3 шаг 3: прерывания и таймер включаем ДО петли обучения.
        // С этого момента любая нить может быть вытеснена в любой точке —
        // механизм переключения един для кооперативного и вытесняющего путей.
        let apic_base = unsafe { crate::interrupts::rdmsr_pub(0x1B) };
        let _ = stdout.write_fmt(format_args!(
            "APIC_BASE = {:#x} (EXTD={}), CS={:#x} SS={:#x}\r\n",
            apic_base,
            apic_base & (1 << 10) != 0,
            crate::interrupts::KERNEL_CS.load(core::sync::atomic::Ordering::Relaxed),
            crate::interrupts::KERNEL_SS.load(core::sync::atomic::Ordering::Relaxed),
        ));
        crate::interrupts::InterruptManager::enable();
        crate::interrupts::InterruptManager::setup_timer();
        let _ = stdout.write_fmt(format_args!(
            "Interrupts + LAPIC timer active (vec 0x20, preemptive scheduling).\r\n"
        ));

        // Фаза 1 — контур обучения: импульс Ствола + кооперативная уступка
        // (int 0x40). Таймер тоже работает, так что переключение смешанное.
        for i in 0..10 {
            let _ = stdout.write_fmt(format_args!("Pulse iteration {}: \r\n", i));
            // Ствол: рассылка LifePulse + watchdog (рефлекторный рестарт упавших
            // нейронов). Оба глобала лочатся в своём блоке, чтобы schedule()
            // ниже не вызывался под чужим локом.
            {
                let mut sched_guard = SCHEDULER.lock();
                let mut disp_guard = DISPATCHER.lock();
                if let (Some(s), Some(d)) = (sched_guard.as_mut(), disp_guard.as_mut()) {
                    crate::stem::pulse(s, d, &mut stdout);
                }
            }
            // Переключение на нейроны. schedule() — это int 0x40, трамплин
            // сам берёт лок SCHEDULER — вызываем без захваченного лока.
            unsafe {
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

        // Фаза 2 — чистое вытеснение. main НЕ вызывает schedule(): единственный
        // способ для нейронов выполниться — быть переключёнными тиком таймера.
        // Главный критерий успеха WP-3.
        let _ = stdout.write_fmt(format_args!(
            "Preemption phase: main holds no yield, timer drives neurons.\r\n"
        ));
        for _wait in 0..15 {
            let mut spin = 0u64;
            while spin < 2_000_000 {
                core::hint::spin_loop();
                spin += 1;
            }
            // Импульс Ствола (watchdog + LifePulse) — под локами, поэтому
            // вытеснение в этот момент невозможно; между итерациями — возможно.
            {
                let mut sched_guard = SCHEDULER.lock();
                let mut disp_guard = DISPATCHER.lock();
                if let (Some(s), Some(d)) = (sched_guard.as_mut(), disp_guard.as_mut()) {
                    crate::stem::pulse(s, d, &mut stdout);
                }
            }
            let _ = stdout.write_fmt(format_args!(
                "ticks = {}\r\n",
                crate::interrupts::ticks(),
            ));
        }

        // Вытеснение сработало, если веса продолжили расти и после того,
        // как main перестал уступать процессор.
        let (w01b, w12b) = {
            let syn = SYNAPSES.lock();
            (syn[0].weight, syn[1].weight)
        };
        let _ = stdout.write_fmt(format_args!(
            "Preemption test complete. Synapse weights: stem->thalamus={}, thalamus->cortex={}\r\n",
            w01b, w12b
        ));

    let _ = stdout.write_fmt(format_args!("Plasticity Test Finished.\r\n"));

    // WP-4: пробуждаем орган чувств. До этого момента сенсор был в Terminated
    // (watchdog его игнорировал — фазы обучения прошли нетронутыми). Теперь
    // ядро готово принимать внешний ввод: нить-сенсор опрашивает COM1 и
    // превращает байты в синаптические сигналы Data для Таламуса.
    {
        let mut sched_guard = SCHEDULER.lock();
        if let Some(s) = sched_guard.as_mut() {
            s.wake_up(crate::sensors::SENSOR_NEURON_ID);
        }
    }
    // WP-7: пробуждаем второй орган чувств — клавиатуру (слот 4). Тот же
    // режим: до этого момента нейрон был в Terminated, фазы обучения шли
    // нетронутыми. Первый такт сенсор сбросит мусор инициализации firmware.
    {
        let mut sched_guard = SCHEDULER.lock();
        if let Some(s) = sched_guard.as_mut() {
            s.wake_up(crate::sensors::KBD_NEURON_ID);
        }
    }
    // WP-8: пробуждаем третий орган чувств — диск (слот 5). До этого
    // момента нейрон был в Terminated, фазы обучения прошли нетронутыми.
    // Первый такт выставит nIEN и детектирует устройство с загрузочным MBR.
    {
        let mut sched_guard = SCHEDULER.lock();
        if let Some(s) = sched_guard.as_mut() {
            s.wake_up(crate::sensors::DISK_NEURON_ID);
        }
    }
    // WP-10: пробуждаем четвёртый орган чувств — сеть (слот 6). До этого
    // момента нейрон был в Terminated, фазы обучения прошли нетронутыми.
    // Первый такт проинициализирует e1000: PCI-пробинг по vendor/device id,
    // BAR0, RX-кольцо из 8 дескрипторов и приём по поллингу (никаких
    // прерываний устройства — IMC маскирует все, а 8259 и так замаскован).
    {
        let mut sched_guard = SCHEDULER.lock();
        if let Some(s) = sched_guard.as_mut() {
            s.wake_up(crate::sensors::NET_NEURON_ID);
        }
    }
    let _ = stdout.write_fmt(format_args!(
        "Sensory neuron online: send bytes via serial (COM1).\r\n"
    ));
    let _ = stdout.write_fmt(format_args!(
        "Keyboard neuron online: type keys via qemu_type (PS/2).\r\n"
    ));
    let _ = stdout.write_fmt(format_args!(
        "Disk neuron online: reading MBR sector 0 via ATA PIO.\r\n"
    ));
    let _ = stdout.write_fmt(format_args!(
        "Network neuron online: send frames via send_net_test.py (e1000).\r\n"
    ));

    // Главная нить завершила обучение. Нейроны продолжают жить по тикам
    // таймера и watchdog'у Ствола. Сенсор крутится под вытесняющим
    // планировщиком и читает COM1; здесь мы лишь наблюдаем за счётчиком
    // принятых байтов и печатаем его, когда он меняется. Ядро не падает.
    let mut last_bytes = 0u64;
    // WP-7: счётчик нажатий клавиатуры для диагностики (печать только при
    // росте — тот же принцип, что у COM1-счётчика).
    let mut last_keys = 0u64;
    // WP-8: счётчик прочитанных секторов для диагностики (печать только при
    // росте — тот же принцип, что у COM1/kbd-счётчиков).
    let mut last_sectors = 0u64;
    // WP-10: счётчик принятых сетевых пакетов для диагностики (печать только
    // при росте — тот же принцип, что у остальных счётчиков органов чувств).
    let mut last_packets = 0u64;
    // WP-12: счётчик кадров host-Коры (EtherType 0x88B5 + magic "PMOS").
    let mut last_cortex_frames = 0u64;
    // WP-12b: счётчик отправленных TX-кадров.
    let mut last_tx_sent = 0u64;
    // WP-5: базовые веса сенсорных синапсов — 1/1 (SynapseWeight::new).
    // WP-9: сенсорных путей теперь три — по одному на орган чувств
    // (COM1/kbd/disk), каждый — пара синапсов. Печать только при росте
    // любого из них: так видна реакция контура на ввод и видно, **какой**
    // орган сработал (его путь укрепляется отдельно от остальных).
    // WP-10: путей четыре — добавлен сетевой (пара [8]/[9]).
    // WP-12: пятый путь — host-Кора (пара [10]/[11]).
    let mut last_sensory = (1u32, 1u32, 1u32, 1u32, 1u32, 1u32, 1u32, 1u32, 1u32, 1u32);
    loop {
        // Тот же ритм, что в фазе 2: ~2M spin между проверками, чтобы не
        // заливать serial плотным потоком диагностики.
        let mut spin = 0u64;
        while spin < 2_000_000 {
            core::hint::spin_loop();
            spin += 1;
        }

        // Будим сенсор: он опросит COM1 за один такт и снова уснёт
        // (см. `sensor_task` — почему сон обязателен). Без этого сенсор
        // остался бы Sleeping навсегда.
        {
            let mut sched_guard = SCHEDULER.lock();
            if let Some(s) = sched_guard.as_mut() {
                s.wake_up(crate::sensors::SENSOR_NEURON_ID);
            }
        }
        // WP-7: будим и клавиатуру — тот же ритм (один такт опроса i8042
        // за wake_up, затем sleep + int 0x40).
        {
            let mut sched_guard = SCHEDULER.lock();
            if let Some(s) = sched_guard.as_mut() {
                s.wake_up(crate::sensors::KBD_NEURON_ID);
            }
        }
        // WP-8: будим и диск — тот же ритм (одно чтение сектора 0 за
        // wake_up, затем sleep + int 0x40).
        {
            let mut sched_guard = SCHEDULER.lock();
            if let Some(s) = sched_guard.as_mut() {
                s.wake_up(crate::sensors::DISK_NEURON_ID);
            }
        }
        // WP-10: будим и сеть — тот же ритм (один опрос RX-кольца e1000
        // за wake_up, затем sleep + int 0x40).
        {
            let mut sched_guard = SCHEDULER.lock();
            if let Some(s) = sched_guard.as_mut() {
                s.wake_up(crate::sensors::NET_NEURON_ID);
            }
        }

        let received = crate::sensors::sensor_bytes();
        if received != last_bytes {
            last_bytes = received;
            let _ = stdout.write_fmt(format_args!(
                "sensor: {} bytes received, {} overruns\r\n",
                received,
                crate::sensors::sensor_overruns()
            ));
        }

        // WP-7: реакция на клавиатурный ввод. Счётчик растёт только на
        // make-коды нажатий (break-коды фильтруются в `kbd_task`).
        let pressed = crate::sensors::kbd_keys();
        if pressed != last_keys {
            last_keys = pressed;
            let _ = stdout.write_fmt(format_args!("kbd: {} keys pressed\r\n", pressed));
        }

        // WP-8: реакция на чтение диска. Счётчик растёт только на успешные
        // чтения сектора 0 (сигнатура MBR `0x55AA` на месте); неудачи
        // считаются отдельно — если растут только ошибки, накопитель
        // недоступен или это не загрузочный диск.
        let sectors = crate::sensors::disk_sectors();
        if sectors != last_sectors {
            last_sectors = sectors;
            let _ = stdout.write_fmt(format_args!(
                "disk: {} sectors read, {} errors\r\n",
                sectors,
                crate::sensors::disk_errors()
            ));
        }

        // WP-10: реакция на сетевой ввод. Счётчик растёт на каждый кадр,
        // прошедший RX-фильтр e1000 (broadcast по BAM); инициализация NIC
        // и любые неудачи считаются отдельно в `net_errors`.
        // WP-12: отдельно считаются кадры host-Коры (EtherType 0x88B5 +
        // magic "PMOS") — видно, что шлюз распознал именно их.
        let packets = crate::sensors::net_packets();
        let cortex_frames = crate::sensors::cortex_frames();
        let tx_sent = crate::sensors::tx_sent();
        if packets != last_packets || cortex_frames != last_cortex_frames || tx_sent != last_tx_sent {
            last_packets = packets;
            last_cortex_frames = cortex_frames;
            last_tx_sent = tx_sent;
            let _ = stdout.write_fmt(format_args!(
                "net: {} packets received, {} errors, {} cortex frames, TX {} sent\r\n",
                packets,
                crate::sensors::net_errors(),
                cortex_frames,
                tx_sent
            ));
        }

        // WP-5: реакция контура на сенсорный ввод. Таламус перенаправил Data
        // в Кору как SensoryGate; если синапсы сенсорного пути укрепились —
        // сигнал прошёл весь контур «орган чувств → Таламус → Кора».
        // WP-9: путей три, и каждый укрепляется независимо — по весам видно,
        // какой орган в данный момент генерирует ввод.
        // WP-10: путей четыре — добавлен сетевой (пара [8]/[9]).
        // WP-12: пятый путь — host-Кора (пара [10]/[11]).
        let (
            w_com_t, w_t_com_c,
            w_kbd_t, w_t_kbd_c,
            w_disk_t, w_t_disk_c,
            w_net_t, w_t_net_c,
            w_cx_t, w_t_cx_c,
        ) = {
            let syn = SYNAPSES.lock();
            (
                syn[2].weight, syn[3].weight, // COM1
                syn[4].weight, syn[5].weight, // клавиатура
                syn[6].weight, syn[7].weight, // диск
                syn[8].weight, syn[9].weight, // сеть
                syn[10].weight, syn[11].weight, // host-Кора
            )
        };
        let now_sensory = (
            w_com_t, w_t_com_c,
            w_kbd_t, w_t_kbd_c,
            w_disk_t, w_t_disk_c,
            w_net_t, w_t_net_c,
            w_cx_t, w_t_cx_c,
        );
        if now_sensory != last_sensory {
            last_sensory = now_sensory;
            let _ = stdout.write_fmt(format_args!(
                "thalamic routing: com1=[{},{}] kbd=[{},{}] disk=[{},{}] net=[{},{}] cortex=[{},{}]\r\n",
                w_com_t, w_t_com_c,
                w_kbd_t, w_t_kbd_c,
                w_disk_t, w_t_disk_c,
                w_net_t, w_t_net_c,
                w_cx_t, w_t_cx_c
            ));
        }
    }
}

/// Обработчик паники (стратегия abort, таргет UEFI).
///
/// Раньше `#[panic_handler]` поставлял крейт `uefi-services`; после отказа от
/// него нужно своё: печатаем место паники в UART и останавливаемся.
#[panic_handler]
fn panic_handler(info: &core::panic::PanicInfo) -> ! {
    crate::console::uart_write_str("PANIC");
    use core::any::Any;
    if let Some(msg) = info.payload().downcast_ref::<&'static str>() {
        crate::console::uart_write_str(": ");
        crate::console::uart_write_str(msg);
    }
    if let Some(loc) = info.location() {
        crate::console::uart_write_str(" at ");
        crate::console::uart_write_str(loc.file());
        crate::console::uart_write_str(":");
        crate::console::uart_write_dec(loc.line() as u64);
    }
    crate::console::uart_write_str("\r\n");
    loop {
        core::hint::spin_loop();
    }
}
