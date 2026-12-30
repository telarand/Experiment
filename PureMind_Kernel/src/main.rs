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
    "    mov rcx, rbx",          // MSVC ABI (uefi): аргумент в rcx
    "    mov rdi, rbx",          // SysV ABI (none): аргумент в rdi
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
mod libm_shim;
mod syscall;
mod elf;
mod memory;
mod bios;
mod habits;
mod limbic;
mod neurolog;
mod programs;

use crate::console::UartWriter;
use core::fmt::Write;
use crate::ipc::{Path, SignalType, SynapseDispatcher, SynapseMessage, MAX_NEURONS, USER_CORTEX_NEURON_ID};
use crate::scheduler::{LimbicScheduler, Thread, ThreadState};

// Глобальный планировщик и диспетчер для доступа из задач.
// spin::Mutex вместо static mut: безопасно при вытеснении (нет UB через &mut static).
// Глобальный планировщик и диспетчер для доступа из задач.
// spin::Mutex вместо static mut: безопасно при вытеснении (нет UB через &mut static).
/// Такты обучения, пропущенные из-за занятого SYNAPSES (best-effort `try_lock`).
/// Растёт — контур перегружен и обучение молча отстаёт.
pub static SYNAPSE_SKIPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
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
use crate::ipc::SYNAPSES;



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
pub extern "efiapi" fn efi_main(image_handle: *mut u8, system_table: *mut u8) -> usize {
    // Прерывания запрещены до загрузки своей IDT: после ExitBootServices
    // обработчик таймера прошивки живёт на освобождённой памяти, и тик в
    // окне между EBS и нашей IDT роняет систему (#UD в коде прошивки).
    unsafe { core::arch::asm!("cli") }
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
                crate::paging::enable_nxe();
                // Прошивка больше не нужна: прерывания запрещены до своей IDT.
                unsafe { core::arch::asm!("cli") }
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

/// Переслать сигнал, принятый Корой ядра, **всем** программам Ring 3.
///
/// payload = [тип сигнала, орган-источник (payload[1] гейта), payload[0]].
fn forward_to_user_cortex(msg: &SynapseMessage) {
    let mut payload = [0u8; 32];
    payload[0] = msg.signal_type as u8;
    payload[1] = msg.payload[1];
    payload[2] = msg.payload[0];
    // Адресаты собираются под локом планировщика, а сигналы идут через
    // синапс `CortexToUserCortex` уже без лока: `transmit` сам берёт лок,
    // чтобы возбудить нейрон (Этап IX).
    let (targets, count) = {
        let mut guard = SCHEDULER.lock();
        let Some(sched) = guard.as_mut() else { return };
        let mut ids = [0u32; MAX_NEURONS];
        let mut n = 0;
        for slot in sched.threads.iter() {
            if let Some(t) = slot.as_ref().filter(|t| t.is_user) {
                ids[n] = t.id;
                n += 1;
            }
        }
        (ids, n)
    };
    for id in &targets[..count] {
        let forwarded = SynapseMessage::new(2, *id, SignalType::Data, msg.priority, payload);
        crate::ipc::transmit(Path::CortexToUserCortex, forwarded);
    }
}

/// Загрузить и запустить программы Ring 3 (нейроны 7, 8, …): каждая в своём
/// окне региона, со своими кадрами кода, данных и стека.
///
/// WP-26: образы программ читаются с системного диска (`programs.rs`,
/// магазин `PMOSPROG` на LBA 2048). Если магазин отсутствует или испорчен,
/// Кора работает со встроенной копией (`include_bytes!`) — это резерв, а не
/// основной путь: сценарий `programs` доказывает, что на диске исполняется
/// именно тот образ, который туда записали, без пересборки ядра.
fn start_user_cortex() -> Result<(), &'static str> {
    /// Резервная копия программы: с ней Кора работает без магазина на диске.
    const CORTEX_ELF: &[u8] = include_bytes!("../user/cortex_user.elf");
    crate::paging::debug_dump();
    match crate::programs::init(crate::sensors::boot_disk()) {
        Ok(n) => {
            let _ = writeln!(UartWriter, "programs: {} from disk store (LBA {})", n, crate::programs::STORE_LBA);
            for i in 0..n {
                let _ = writeln!(
                    UartWriter,
                    "programs: [{}] {} {} bytes",
                    i,
                    crate::programs::name(i).unwrap_or("?"),
                    crate::programs::image(i).map_or(0, |img| img.len())
                );
            }
        }
        Err(why) => {
            let _ = writeln!(UartWriter, "programs: disk store unavailable ({why}) - built-in copy");
        }
    }
    for i in 0..crate::ipc::USER_PROGRAM_COUNT as u64 {
        let id = crate::ipc::USER_CORTEX_NEURON_ID + i as u32;
        let window = crate::paging::USER_VA_BASE + i * crate::paging::USER_PROGRAM_WINDOW;
        let image = crate::programs::image(i as usize).unwrap_or(CORTEX_ELF);
        let (entry, pages) = crate::elf::load_windowed(image, window)?;
        let stack_pages = crate::elf::map_stack(window)?;
        let kernel_stack = crate::allocator::allocate_stack_for(4096, "usercortex")
            .ok_or("no kernel stack")?;
        let thread = Thread::new_user(
            id,
            kernel_stack,
            12,
            entry as usize,
            crate::elf::stack_top(window) as usize,
        );
        {
            let mut guard = SCHEDULER.lock();
            let sched = guard.as_mut().ok_or("no scheduler")?;
            sched.add_thread(thread).map_err(|_| "no slot")?;
            sched.wake_up(id);
        }
        let _ = writeln!(
            UartWriter,
            "User program (Ring 3): neuron {} entry={:#x} pages={} stack={}",
            id, entry, pages, stack_pages
        );
    }
    let _ = writeln!(UartWriter, "paging: frames free={}", crate::paging::frames_free());
    Ok(())
}

/// Собственный стек главной нити.
///
/// До входа в [`kernel_main`] главная нить работает на чужом стеке —
/// загрузчика (BIOS, вершина 0x9C000) или прошивки (UEFI). Его размер и
/// соседние области ядру не подконтрольны: в UEFI-режиме стек прошивки
/// упирался в образ ядра, и углубление стека (например, чтение магазина
/// программ из главной нити) портило `.bss`/`.rodata` (DEBT №27). Поэтому
/// ядро сразу переходит на собственный стек и на старый не возвращается.
const MAIN_STACK_SIZE: usize = 64 * 1024;

#[repr(align(16))]
struct MainStack([u8; MAIN_STACK_SIZE]);

static mut MAIN_STACK: MainStack = MainStack([0; MAIN_STACK_SIZE]);

/// Точка входа ядра, общая для обоих путей загрузки: переключиться на
/// собственный стек главной нити и продолжить на нём.
pub(crate) fn kernel_main() {
    let sp = unsafe { core::ptr::addr_of!(MAIN_STACK) as usize } + MAIN_STACK_SIZE;
    // Выравнивание по SysV: перед `call` RSP кратен 16, после входа в
    // функцию — RSP % 16 == 8. Назад на старый стек не возвращаемся.
    unsafe {
        core::arch::asm!(
            "mov rsp, {sp}",
            "call {entry}",
            "ud2",
            sp = in(reg) sp,
            entry = sym kernel_main_on_stack,
            options(noreturn),
        );
    }
}

fn kernel_main_on_stack() {
    let mut stdout = UartWriter;
    let _ = stdout.clear();
    let loader = if crate::bios::BOOT_SOURCE.load(core::sync::atomic::Ordering::Relaxed) == 1 {
        "own BIOS bootloader"
    } else {
        "UEFI loader"
    };
    let _ = stdout.write_fmt(format_args!("Hello, Pure Mind OS! ({loader})\r\n"));
    let _ = stdout.write_fmt(format_args!("Kernel successfully awake.\r\n"));

    let _ = stdout.write_fmt(format_args!("Initializing Plasticity System...\r\n"));


    // Временная IDT на селекторах прошивки: пока своя GDT не загружена,
    // исключение в ядре увидит наш обработчик, а не мёртвую прошивка.
    crate::interrupts::InterruptManager::init();
    let _selectors = crate::gdt::init();
    // Основная IDT — уже на наших селекторах (записи запоминают CS).
    crate::interrupts::InterruptManager::init();

    // Стеки нейронов — из аллокатора WP-2 (динамические, с учётом владельца).
    // Заменяют статические STACK_*: снимают warning static_mut_refs и дают
    // Стволу программную изоляцию регионов (allocator::regions_of).
    // GDT — до IDT: записи IDT запоминают текущий селектор кода.
    // С этого момента исключение в ядре попадает в наш обработчик, а не в прошивку.
    // InterruptManager захватит CS/SS уже из нашей GDT для кадров iretq нитей.
    // WP-3: полная 256-векторная IDT — после GDT: захватывает уже наши CS/SS.


    // WP-3: полная 256-векторная IDT + маскировка 8259 (таймер — LAPIC на 0x20).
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

    *DISPATCHER.lock() = Some(SynapseDispatcher::new());

    let mut sched = LimbicScheduler::new();

        // --- ФУНКЦИОНАЛЬНЫЕ ОТДЕЛЫ МОЗГА ---

        // 1. Ствол (Stem) - Генерирует импульсы
        //
        // WP-19/20: Ствол исполняет запросы из Ring 3 (`SystemRequest`):
        // каждое действие выполняется здесь, в Ring 0, результат уходит
        // обратно Коре Ring 3 сообщением `StemReply` (её будит отправитель).
        extern "C" fn stem_task() {
            if let Some(disp) = DISPATCHER.lock().as_mut() {
                let msg = SynapseMessage::new(0, 1, SignalType::LifePulse, 20, [0xAA; 32]);
                let _ = disp.send(msg);
            }
            loop {
                let msg = DISPATCHER
                    .lock()
                    .as_mut()
                    .and_then(|d| d.receive(0));
                let Some(msg) = msg else { break };
                if msg.signal_type != SignalType::SystemRequest {
                    continue;
                }
                let request = crate::syscall::Request::from_payload(&msg.payload);
                let reply = crate::syscall::execute(&request, msg.source_id);
                let mut payload = [0u8; 32];
                payload[..8].copy_from_slice(&[reply.status as u8, (reply.status >> 8) as u8,
                    (reply.status >> 16) as u8, (reply.status >> 24) as u8,
                    reply.arg as u8, (reply.arg >> 8) as u8, (reply.arg >> 16) as u8, (reply.arg >> 24) as u8]);
                payload[8..32].copy_from_slice(&reply.data);
                let success = reply.status == 0;
                // Обучение с конкуренцией: успех по сигналу органа укрепляет
                // его путь и ослабляет пути остальных органов.
                if success && request.organ() != 0 {
                    crate::memory::reinforce_organ(request.organ());
                }
                let reply_msg = SynapseMessage::new(
                    0,
                    msg.source_id,
                    SignalType::StemReply,
                    20,
                    payload,
                );
                let sent = crate::ipc::transmit(Path::StemToUserCortex, reply_msg);
                // Этап VIII (WP-29), базальные ганглии: Кора ответила на стимул
                // `data[1]` органа `data[0]` действием, и исход известен —
                // привычка (`habits::observe`) крепнет или слабеет.
                if request.action == crate::syscall::action::PROBE {
                    crate::habits::observe(
                        request.organ() as u8,
                        request.data[1],
                        request.action,
                        request.arg,
                        success,
                    );
                }
                // Обучение (Этап IX, WP-32): исход действия — сигнал лимбической
                // системе. Дофамин усиливает *все* синапсы со свежим следом —
                // весь путь «орган → Таламус → Кора Ring 3 → Ствол», который
                // привёл к результату; неудача ослабляет его же.
                if sent {
                    crate::limbic::reward(if success { 1 } else { -1 });
                }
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
                        // Импульс жизни — это сигнал ствола таламусу
                        // (проход по `StemToThalamus`); ответ таламуса коре —
                        // фоновый гейт бодрствования: он лишь подпитывает
                        // потенциал Коры (W_AROUSAL) и сам её не будит.
                        SYNAPSES[Path::StemToThalamus as usize].pre_spike();
                        let gate_msg = SynapseMessage::new(
                            1, 2, SignalType::ThalamicGate,
                            crate::ipc::W_AROUSAL, [0xBB; 32],
                        );
                        crate::ipc::transmit(Path::ThalamusToCortex, gate_msg);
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
                        // Гейт уходит в Кору по синапсу «Таламус → Кора»
                        // этого органа: будит ли он Кору — решает эффективность
                        // синапса и её потенциал (Этап IX), а не `wake_up`.
                        let gate_path = match msg.source_id {
                            crate::sensors::SENSOR_NEURON_ID => Path::ThalamusToCortexCom1,
                            crate::sensors::KBD_NEURON_ID => Path::ThalamusToCortexKbd,
                            crate::sensors::DISK_NEURON_ID => Path::ThalamusToCortexDisk,
                            _ => Path::ThalamusToCortexNet,
                        };
                        let mut payload = [0u8; 32];
                        payload[0] = msg.payload[0];
                        // WP-9: идентификатор органа-источника для Коры —
                        // по нему Кора выбирает, какой синапс укрепить.
                        payload[1] = msg.source_id as u8;
                        let gate_msg = SynapseMessage::new(
                            1, 2, SignalType::SensoryGate,
                            SYNAPSES[gate_path as usize].weight(), payload,
                        );
                        crate::ipc::transmit(gate_path, gate_msg);
                    }
                    SignalType::CortexRequest => {
                        // WP-12: запрос от host-Коры (шлюз сети разобрал
                        // кадр 0x88B5 и завернул его в IPC). Это не
                        // сенсорный ввод: payload — произвольные данные
                        // Коры, поэтому фильтр `payload[0] == 0` здесь не
                        // применяется. Путь отдельный — пара [10]/[11],
                        // чтобы не смешивать Кору с сетевым органом чувств.
                        let gate_msg = SynapseMessage::new(
                            1, 2, SignalType::CortexRequest,
                            SYNAPSES[Path::ThalamusToCortexHost as usize].weight(), msg.payload,
                        );
                        crate::ipc::transmit(Path::ThalamusToCortexHost, gate_msg);
                    }
                    SignalType::TaskResult => {
                        // WP-13: результат задачи от host-Коры. Тот же
                        // транспорт, что у запроса, но payload несёт
                        // `task_id` и флаг успеха — Таламус их не
                        // интерпретирует, только доставляет в Кору.
                        let gate_msg = SynapseMessage::new(
                            1, 2, SignalType::TaskResult,
                            SYNAPSES[Path::ThalamusToCortexHost as usize].weight(), msg.payload,
                        );
                        crate::ipc::transmit(Path::ThalamusToCortexHost, gate_msg);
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
                        {
                            // Фоновый гейт не ассоциативен: он только
                            // подпитал потенциал Коры (см. `ipc::transmit`).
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
                        let _ = gate_syn; // путь отмечен в `transmit` (Этап IX)
                        // «Сон»: команда `S` по COM1 — мозг записывает веса
                        // синапсов на диск памяти (memory.rs) и продолжает
                        // работу с сохранённым состоянием.
                        if msg.payload[1] == crate::sensors::SENSOR_NEURON_ID as u8
                            && msg.payload[0] == b'S'
                        {
                            let syn = &SYNAPSES;
                            // Сон — консолидация (гиппокамп): недавний опыт
                            // переходит из кратковременной памяти (следы
                            // активности) в долговременную эффективность;
                            // неиспользованное затухает; всё сохраняется.
                            let pressure = crate::limbic::slept(crate::interrupts::ticks());
                            let consolidated = crate::memory::consolidate();
                            let decayed = crate::memory::decay_unused();
                            match crate::memory::save() {
                                Ok(n) => {
                                    let _ = writeln!(UartWriter, "sleep: consolidated {} recent paths, decayed {} paths, memory saved ({} paths), sleep pressure {} -> 0", consolidated, decayed, n, pressure);
                                    let _ = writeln!(UartWriter, "sleep: habits saved ({})", crate::habits::count());
                                }
                                Err(e) => {
                                    let _ = writeln!(UartWriter, "sleep: consolidated {} recent paths, decayed {} paths, save failed: {}, sleep pressure {} -> 0", consolidated, decayed, e, pressure);
                                }
                            }
                        }
                    }
                    SignalType::CortexRequest => {
                        // WP-12: запрос host-Коры дошёл до Коры через
                        // Таламус — укрепляем cortex-путь [11]. Это
                        // отдельная пара от сенсорного сетевого пути:
                        // запрос Коры — не «орган чувств», а её
                        // собственная линия связи.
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
                        // Исход — в лимбическую систему: дофамин учит все
                        // недавние пути (Этап IX, WP-32), а не один счётчик.
                        crate::limbic::reward(if success { 1 } else { -1 });
                    }
                    _ => {}
                }
                // WP-20: Кора ядра пересылает каждый прошедший сигнал
                // Коре Ring 3 (нейрон 7) и будит её — это «внимание»:
                // сенсорный ввод доходит до когнитивного слоя.
                // Этап VIII (WP-29): прежде чем будить Кору, Таламус
                // спрашивает базальные ганглии — нет ли на этот стимул
                // привычки. Есть — Ствол исполняет её сам (дешевле «вспышки»
                // Коры), и Кора спит; привычка только что угасла или её нет —
                // стимул уходит Коре.
                let served = msg.signal_type == SignalType::SensoryGate
                    && msg.payload[0] != b'S'
                    && crate::habits::serve(msg.payload[1], msg.payload[0]);
                if !served {
                    forward_to_user_cortex(&msg);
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

        // Память мозга: если на диске памяти есть сохранённое состояние —
    // мозг продолжает учиться с того места, где «уснул».
    {
        let syn = &SYNAPSES;
        match crate::memory::load() {
            Ok(n) => {
                let (a, b, c, d) = crate::memory::summary();
                let _ = stdout.write_fmt(format_args!(
                    "memory: restored {} paths from disk memory (stem->thalamus={} thalamus->cortex={} com1={} user->stem={})\r\n",
                    n, a, b, c, d
                ));
            }
            Err(e) => {
                let _ = stdout.write_fmt(format_args!("memory: fresh brain ({})\r\n", e));
            }
        }
        // Процедурная память — привычки (Этап VIII): тот же диск, сектор 2.
        match crate::habits::load() {
            Ok(n) => {
                let _ = stdout.write_fmt(format_args!("habits: restored {} from disk memory\r\n", n));
            }
            Err(e) => {
                let _ = stdout.write_fmt(format_args!("habits: none ({})\r\n", e));
            }
        }
    }
    // Мозг просыпается отдохнувшим: давление сна отсчитывается от старта.
    crate::limbic::slept(0);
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
            let syn = &SYNAPSES;
            (SYNAPSES[Path::StemToThalamus as usize].weight(), SYNAPSES[Path::ThalamusToCortex as usize].weight())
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
            let syn = &SYNAPSES;
            (SYNAPSES[Path::StemToThalamus as usize].weight(), SYNAPSES[Path::ThalamusToCortex as usize].weight())
        };
        let _ = stdout.write_fmt(format_args!(
            "Preemption test complete. Synapse weights: stem->thalamus={}, thalamus->cortex={}\r\n",
            w01b, w12b
        ));

    let _ = stdout.write_fmt(format_args!("Plasticity Test Finished.\r\n"));

    // WP-20: запустить Кору в Ring 3. Пользовательская программа встроена
    // в ядро (ELF), копируется в регион Ring 3 и стартует как нейрон 7 на
    // собственном стеке ядра. До первого сигнала она напечатает свой CPL.
    if let Err(e) = start_user_cortex() {
        let _ = stdout.write_fmt(format_args!("FATAL: user programs not started: {}\r\n", e));
    }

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
    let mut last_sensory = [1u32; 13];
    // Ствол следит за жизненными показателями: раз в несколько итераций
    // печатает состояние каждого нейрона (R — готов/исполняется, S — спит,
    // T — завершён) и то, кто сейчас владеет процессором.
    let mut vitals_tick = 0u32;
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

        vitals_tick += 1;
        if vitals_tick % 16 == 0 {
            let mut guard = SCHEDULER.lock();
            if let Some(s) = guard.as_mut() {
                let mut states = [b'-'; MAX_NEURONS];
                for (i, slot) in s.threads.iter().enumerate() {
                    if let Some(t) = slot.as_ref() {
                        states[i] = match t.state {
                            ThreadState::Ready | ThreadState::Running => b'R',
                            ThreadState::Sleeping => b'S',
                            ThreadState::Terminated => b'T',
                        };
                    }
                }
                let mut drops = [0u64; MAX_NEURONS];
                for (i, c) in crate::ipc::DROPPED_BY_TARGET.iter().enumerate() {
                    drops[i] = c.load(core::sync::atomic::Ordering::Relaxed);
                }
                // Этап IX: потенциалы (кто возбуждён) и число спайков нейронов.
                let mut p = [0u32; MAX_NEURONS];
                let mut fired = [0u64; MAX_NEURONS];
                for (i, slot) in s.threads.iter().enumerate() {
                    if let Some(t) = slot.as_ref() {
                        p[i] = t.potential;
                        fired[i] = t.fired;
                    }
                }
                let _ = stdout.write_fmt(format_args!(
                    "vitals: states={} current={} ticks={} p={:?} fired={:?} dropped[by target]={:?}\r\n",
                    core::str::from_utf8(&states).unwrap_or("?"),
                    s.current_thread,
                    s.global_ticks,
                    &p[..9],
                    &fired[..9],
                    drops
                ));
            }
        }

        // Журнал нейронов (Этап IX): строки, накопленные нейронами,
        // выводит главная нить — из нейронов в консоль не пишем.
        crate::neurolog::drain(|line| {
            let _ = stdout.write_fmt(format_args!("{}\r\n", line));
        });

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
            let syn = &SYNAPSES;
            (
                SYNAPSES[Path::Com1ToThalamus as usize].weight(), SYNAPSES[Path::ThalamusToCortexCom1 as usize].weight(), // COM1
                SYNAPSES[Path::KbdToThalamus as usize].weight(), SYNAPSES[Path::ThalamusToCortexKbd as usize].weight(), // клавиатура
                SYNAPSES[Path::DiskToThalamus as usize].weight(), SYNAPSES[Path::ThalamusToCortexDisk as usize].weight(), // диск
                SYNAPSES[Path::NetToThalamus as usize].weight(), SYNAPSES[Path::ThalamusToCortexNet as usize].weight(), // сеть
                SYNAPSES[Path::HostCortexToThalamus as usize].weight(), SYNAPSES[Path::ThalamusToCortexHost as usize].weight(), // host-Кора
            )
        };
        // WP-20: путь Коры Ring 3 — [12] Кора→Кора(Ring 3), [13] запрос, [14] ответ.
        let (w_c_to_u, w_u_to_s, w_s_to_u) = {
            let syn = &SYNAPSES;
            (SYNAPSES[Path::CortexToUserCortex as usize].weight(),
             SYNAPSES[Path::UserCortexToStem as usize].weight(),
             SYNAPSES[Path::StemToUserCortex as usize].weight())
        };
        let now_sensory = [
            w_com_t, w_t_com_c,
            w_kbd_t, w_t_kbd_c,
            w_disk_t, w_t_disk_c,
            w_net_t, w_t_net_c,
            w_cx_t, w_t_cx_c,
            w_c_to_u, w_u_to_s, w_s_to_u,
        ];
        if now_sensory != last_sensory {
            last_sensory = now_sensory;
            let _ = stdout.write_fmt(format_args!(
                "thalamic routing: com1=[{},{}] kbd=[{},{}] disk=[{},{}] net=[{},{}] cortex=[{},{}] user=[{},{},{}]\r\n",
                w_com_t, w_t_com_c,
                w_kbd_t, w_t_kbd_c,
                w_disk_t, w_t_disk_c,
                w_net_t, w_t_net_c,
                w_cx_t, w_t_cx_c,
                w_c_to_u, w_u_to_s, w_s_to_u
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
    if let Some(loc) = info.location() {
        crate::console::uart_write_str(" line=");
        crate::console::uart_write_dec(loc.line() as u64);
        crate::console::uart_write_str(" file_ptr=");
        crate::console::uart_write_hex(loc.file().as_ptr() as u64);
        crate::console::uart_write_str(" len=");
        crate::console::uart_write_dec(loc.file().len() as u64);
        crate::console::uart_write_str("\r\n");
    }
    if let Some(loc) = info.location() {
        crate::console::uart_write_str(" line=");
        crate::console::uart_write_dec(loc.line() as u64);
        crate::console::uart_write_str(" file_ptr=");
        crate::console::uart_write_hex(loc.file().as_ptr() as u64);
        crate::console::uart_write_str(" file_len=");
        crate::console::uart_write_dec(loc.file().len() as u64);
        crate::console::uart_write_str("\r\n");
    }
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

/// Точка входа при загрузке собственным загрузчиком (BIOS, WP-25).
/// Адрес вписывает `tools/mkdisk.py`; аргумент — заголовок загрузчика.
#[no_mangle]
pub extern "C" fn _bios_start(boot_info: u64) -> ! {
    crate::bios::_bios_start(boot_info)
}
