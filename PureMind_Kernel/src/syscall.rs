//! «Нейронный системный вызов»: шлюз Ring 3 ↔ Ring 0 (WP-19).
//!
//! Кора Ring 3 не может трогать железо и ядро — она только **просит**.
//! Запрос проходит лимбическую оценку (есть ли энергия на действие), попадает
//! через синапс в почтовый ящик Ствола (нейрон 0, Ring 0), тот выполняет
//! действие и отвечает сообщением `StemReply`. Это ровно схема из
//! `Интеграция_Ядра.md` §2: Кора решает → лимбическая система оценивает →
//! Таламус/синапсы доставляют → Ствол исполняет и возвращает результат.
//!
//! Транспорт — программное прерывание `int 0x80` (гейт IDT с DPL 3).
//! Процессор переходит на стек ядра потока (TSS.RSP0) и кладёт кадр
//! `iretq`; ассемблерный обработчик долагает 15 регистров — получается тот
//! же блок, что у трамплина планировщика, поэтому переключение потоков из
//! syscall (`YIELD`, `SLEEP`) идёт через общий `switch_from`.
//!
//! ABI (регистры, не C-вызов): `rax` = номер, `rcx`, `rdx`, `r8` = аргументы,
//! результат в `rax`. Отрицательные результаты — коды ошибок (`ERR_*`).

use crate::ipc::{Path, SignalType, SynapseMessage};
use crate::paging::user_range_ok;

pub const NR_SEND: u64 = 1;
pub const NR_RECV: u64 = 2;
pub const NR_YIELD: u64 = 3;
pub const NR_SLEEP: u64 = 4;
pub const NR_REQUEST: u64 = 5;
pub const NR_ENERGY: u64 = 6;
pub const NR_ME: u64 = 7;

pub const ERR_INVALID: u64 = u64::MAX; // -1: плохой адрес/аргумент
pub const ERR_FULL: u64 = u64::MAX - 1; // -2: ящик приёмника полон
pub const ERR_NO_ENERGY: u64 = u64::MAX - 2; // -3: лимбическая оценка отказала
pub const ERR_BAD_NUMBER: u64 = u64::MAX - 3; // -4: неизвестный номер

/// Действия, которые Ствол исполняет для Ring 3.
pub mod action {
    pub const UART_WRITE: u32 = 1;
    pub const DISK_READ: u32 = 2;
    /// «Прощупать» сектор: успех (status 0), если в его начале лежит метка
    /// `PM`. Действие с однозначным исходом — им Кора действует в мире,
    /// когда учится (Этап VIII): награду даёт только «помеченный» сектор.
    pub const PROBE: u32 = 3;
    /// Записать блок памяти программы (20 байт) на диск мозга и прочитать
    /// его обратно — память Коры, переживающая перезагрузку.
    pub const MEM_SAVE: u32 = 4;
    pub const MEM_LOAD: u32 = 5;
}

/// `data[0]` запроса — орган, вызвавший его; `data[1]` — байт стимула, на
/// которым Кора отвечает на этот стимул (0 — стимула не было). По этой паре
/// базальные ганглии (`habits.rs`) учат привычки.
///
/// Цена действия в единицах энергии (лимбическая оценка).
pub const fn energy_cost(action: u32) -> u32 {
    match action {
        action::UART_WRITE => 5,
        action::DISK_READ | action::PROBE => 10,
        action::MEM_SAVE | action::MEM_LOAD => 8,
        _ => 1,
    }
}

pub const SEND_COST: u32 = 1;

/// Содержимое `payload` сообщения `SystemRequest` (32 байта).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Request {
    pub action: u32,
    pub arg: u32,
    pub data: [u8; 24],
}

impl Request {
    /// Орган, чей сигнал вызвал запрос (`data[0]`): для конкуренции путей.
    pub fn organ(&self) -> u32 {
        self.data[0] as u32
    }
}

/// Содержимое `payload` сообщения `StemReply` (32 байта).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Reply {
    /// 0 — успех, иначе код неудачи.
    pub status: u32,
    pub arg: u32,
    pub data: [u8; 24],
}

impl Reply {
    /// `data[20..24]` — номер исполненного действия: Кора различает,
    // / на какой из своих запросов пришёл ответ.
    pub fn for_action(action: u32, status: u32, arg: u32, mut data: [u8; 24]) -> Self {
        data[20..24].copy_from_slice(&action.to_le_bytes());
        Self { status, arg, data }
    }

    pub fn action(&self) -> u32 {
        u32::from_le_bytes(core::array::from_fn(|i| self.data[20 + i]))
    }
}

// ── Ассемблерный обработчик int 0x80 ────────────────────────────────────────
// Порядок push обратен порядку pop и совпадает с трамплином в main.rs:
// в памяти (снизу вверх) r15 … rax, затем кадр iretq процессора.
core::arch::global_asm!(
    ".section .text",
    ".global syscall_handler_asm",
    "syscall_handler_asm:",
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
    "    mov rcx, rbx",          // MSVC ABI (uefi): аргумент в rcx
    "    mov rdi, rbx",          // SysV ABI (none): аргумент в rdi
    "    call {dispatch}",       // → rax = блок регистров нити, в которую уходим
    "    mov rsp, rax",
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
    dispatch = sym crate::syscall::dispatch,
);

/// Сохранённый блок регистров. Первым push идёт `rax` — он попадает на
/// вершину блока (индекс 14), последним `r15` (индекс 0). Индекс регистра
/// равен 14 минус его номер в порядке push (rax rcx rdx rbp rbx rdi rsi r8 …).
const R8: usize = 7;
const RDX: usize = 12;
const RCX: usize = 13;
const RAX: usize = 14;

/// Что сделать с текущим потоком после обработки syscall.
enum Next {
    /// Вернуться в Ring 3.
    Resume,
    /// Уступить процессор, оставаясь Ready.
    Yield,
    /// Уснуть до следующего сигнала (поток перезапустится с точки входа).
    Sleep,
}

/// Точка входа обработчика (вызывается только из `syscall_handler_asm`,
/// прерывания выключены). Возвращает блок регистров нити, в которую уходим.
pub extern "C" fn dispatch(old_ptr: *mut usize) -> *mut usize {
    let regs = unsafe { &mut *(old_ptr as *mut [usize; 15]) };
    let next = match regs[RAX] as u64 {
        NR_SEND => {
            let (ret, next) = send(regs[RCX] as u32, regs[RDX] as u8, regs[R8] as u64);
            regs[RAX] = ret as usize;
            next
        }
        NR_RECV => {
            regs[RAX] = recv(regs[RCX] as u64) as usize;
            Next::Resume
        }
        NR_REQUEST => {
            let (ret, next) = request(regs[RCX] as u32, regs[RDX] as u32, regs[R8] as u64);
            regs[RAX] = ret as usize;
            next
        }
        NR_ENERGY => {
            regs[RAX] = with_current(|t| t.energy as usize).unwrap_or(0);
            Next::Resume
        }
        NR_ME => {
            regs[RAX] = current_id().unwrap_or(0) as usize;
            Next::Resume
        }
        NR_YIELD => Next::Yield,
        NR_SLEEP => Next::Sleep,
        _ => {
            regs[RAX] = ERR_BAD_NUMBER as usize;
            Next::Resume
        }
    };

    let mut guard = match crate::SCHEDULER.try_lock() {
        Some(g) => g,
        // Спин-локи в ядре не удерживаются вытесненными нитями, так что
        // занятый лок здесь — теоретическая ситуация: просто вернёмся.
        None => return old_ptr,
    };
    let Some(sched) = guard.as_mut() else {
        return old_ptr;
    };
    match next {
        Next::Resume => old_ptr,
        Next::Yield => crate::scheduler::switch_from(sched, old_ptr as usize) as *mut usize,
        Next::Sleep => {
            let id = sched.current_thread;
            if id != crate::scheduler::MAIN_THREAD {
                if let Some(t) = sched.threads[id].as_mut() {
                    t.state = crate::scheduler::ThreadState::Sleeping;
                }
            }
            crate::scheduler::switch_from(sched, old_ptr as usize) as *mut usize
        }
    }
}

/// Номер текущего user-нейрона (программы Ring 3 различаются по нему).
fn current_id() -> Option<u32> {
    with_current(|t| Some(t.id)).flatten()
}

fn with_current<R>(f: impl FnOnce(&mut crate::scheduler::Thread) -> R) -> Option<R> {
    let mut guard = crate::SCHEDULER.lock();
    let sched = guard.as_mut()?;
    let id = sched.current_thread;
    if id == crate::scheduler::MAIN_THREAD {
        return None;
    }
    sched.threads[id].as_mut().map(f)
}

/// Списать энергию текущего user-потока, если её хватает.
fn charge(cost: u32) -> Result<(), u64> {
    let charged = with_current(|t| {
        if !t.is_user {
            return true;
        }
        if t.energy >= cost {
            t.energy -= cost;
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if charged {
        Ok(())
    } else {
        crate::console::uart_write_str("limbic: request refused (energy < cost ");
        crate::console::uart_write_dec(cost as u64);
        crate::console::uart_write_str(")\r\n");
        Err(ERR_NO_ENERGY)
    }
}

/// Копировать `len` байт из региона пользователя в буфер ядра.
fn copy_from_user(ptr: u64, len: usize) -> Option<[u8; 32]> {
    if !user_range_ok(ptr, len as u64) {
        return None;
    }
    let mut out = [0u8; 32];
    unsafe {
        core::ptr::copy_nonoverlapping(ptr as *const u8, out.as_mut_ptr(), len);
    }
    Some(out)
}

fn send(target: u32, signal: u8, payload_ptr: u64) -> (u64, Next) {
    let Some(me) = current_id() else {
        return (ERR_INVALID, Next::Resume);
    };
    if target >= crate::ipc::MAX_NEURONS as u32 || target == me || signal > 12 {
        return (ERR_INVALID, Next::Resume);
    }
    let Some(payload) = copy_from_user(payload_ptr, 32) else {
        return (ERR_INVALID, Next::Resume);
    };
    if charge(SEND_COST).is_err() {
        return (ERR_NO_ENERGY, Next::Resume);
    }
    let Ok(signal_type) = (match signal {
        0 => Ok(SignalType::Data),
        10 => Ok(SignalType::TaskResult),
        _ => Err(()),
    }) else {
        return (ERR_INVALID, Next::Resume);
    };
    let msg = SynapseMessage::new(me, target, signal_type, 10, payload);
    let sent = crate::DISPATCHER
        .lock()
        .as_mut()
        .map(|d| d.send(msg))
        .is_some_and(|r| r.is_ok());
    if !sent {
        return (ERR_FULL, Next::Resume);
    }
    // Сигнал сам распространяется по контуру: отправитель будит приёмника.
    if let Some(s) = crate::SCHEDULER.lock().as_mut() {
        s.wake_up(target);
    }
    (0, Next::Resume)
}

/// `REQUEST(action, arg, payload_ptr)` — отправить действие Стволу.
fn request(action: u32, arg: u32, payload_ptr: u64) -> (u64, Next) {
    let Some(me) = current_id() else {
        return (ERR_INVALID, Next::Resume);
    };
    let Some(payload) = copy_from_user(payload_ptr, 32) else {
        return (ERR_INVALID, Next::Resume);
    };
    if charge(energy_cost(action)).is_err() {
        return (ERR_NO_ENERGY, Next::Resume);
    }
    let msg = SynapseMessage::new(
        me,
        0,
        SignalType::SystemRequest,
        10,
        payload,
    );
    // Запрос идёт по синапсу «Кора Ring 3 → Ствол»: проход отмечается
    // следом активности (по нему дофамин потом найдёт этот путь), Ствол
    // получает возбуждение и просыпается — он реле с порогом 1 (Этап IX).
    if !crate::ipc::transmit(Path::UserCortexToStem, msg) {
        return (ERR_FULL, Next::Resume);
    }
    let _ = arg;
    (0, Next::Resume)
}

/// `RECV(buf)` — забрать одно сообщение из своего ящика в буфер Ring 3.
fn recv(buf: u64) -> u64 {
    if !user_range_ok(buf, core::mem::size_of::<SynapseMessage>() as u64) {
        return ERR_INVALID;
    }
    let Some(me) = current_id() else {
        return ERR_INVALID;
    };
    let msg = crate::DISPATCHER
        .lock()
        .as_mut()
        .and_then(|d| d.receive(me));
    let Some(msg) = msg else {
        return 0;
    };
    unsafe {
        core::ptr::write_unaligned(buf as *mut SynapseMessage, msg);
    }
    1
}

/// Исполнить действие Стволом (Ring 0). Вызывает нейрон Ствола из своей
/// задачи; пользовательские данные уже скопированы в `Request` ядром.
/// `from` — нейрон, попросивший действие (0 — само ядро, например привычка):
/// от него зависит, в какую ячейку памяти пишут MEM_SAVE/MEM_LOAD.
pub fn execute(req: &Request, from: u32) -> Reply {
    match req.action {
        action::UART_WRITE => {
            // Текст — внутри самого запроса (до 24 байт): Ствол читает
            // только данные, скопированные ядром в момент syscall, и никогда
            // не ходит по указателям в память пользователя, когда та уже
            // могла быть перезаписана перезапущенной программой.
            let len = (req.arg as usize).min(req.data.len());
            for &b in &req.data[..len] {
                crate::console::uart_write_byte(b);
            }
            Reply::for_action(req.action, 0, len as u32, [0; 24])
        }
        action::DISK_READ => {
            let mut sector = [0u8; 512];
            let dev = crate::sensors::boot_disk_dev();
            if !crate::sensors::read_sector(dev, req.arg, &mut sector) {
                return Reply::for_action(req.action, 1, req.arg, [0; 24]);
            }
            let mut data = [0u8; 24];
            data[0..2].copy_from_slice(&sector[510..512]);
            let checksum: u32 = sector.iter().fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
            data[2..6].copy_from_slice(&checksum.to_le_bytes());
            data[6..20].copy_from_slice(&sector[0..14]);
            Reply::for_action(req.action, 0, req.arg, data)
        }
        action::PROBE => {
            let mut sector = [0u8; 512];
            let dev = crate::sensors::boot_disk_dev();
            if !crate::sensors::read_sector(dev, req.arg, &mut sector) {
                return Reply::for_action(req.action, 2, req.arg, [0; 24]);
            }
            let found = &sector[..2] == crate::habits::WORLD_MARK;
            Reply::for_action(req.action, if found { 0 } else { 1 }, req.arg, [0; 24])
        }
        action::MEM_SAVE => {
            let mut block = [0u8; crate::memory::PROGRAM_BLOCK];
            block.copy_from_slice(&req.data[2..2 + crate::memory::PROGRAM_BLOCK]);
            let status = if crate::memory::program_save(from, &block) { 0 } else { 1 };
            Reply::for_action(req.action, status, 0, [0; 24])
        }
        action::MEM_LOAD => {
            let (status, mut data) = match crate::memory::program_load(from) {
                Some(block) => {
                    let mut data = [0u8; 24];
                    data[..crate::memory::PROGRAM_BLOCK].copy_from_slice(&block);
                    (0, data)
                }
                None => (1, [0u8; 24]),
            };
            Reply::for_action(req.action, status, 0, data)
        }
        other => Reply::for_action(other, 0x100 + other, 0, [0; 24]),
    }
}

impl Request {
    pub fn from_payload(payload: &[u8; 32]) -> Self {
        Self {
            action: u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]),
            arg: u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]),
            data: core::array::from_fn(|i| payload[8 + i]),
        }
    }
}
