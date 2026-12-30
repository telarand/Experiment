//! Кора Ring 3 — «когнитивный слой» Pure Mind OS (WP-20).
//!
//! Программа работает в Ring 3: у неё нет доступа к железу и памяти ядра,
//! только syscall-шлюз `int 0x80` (`PureMind_Kernel/src/syscall.rs`). Она —
//! нейрон №7: просыпается, когда Кора ядра пересылает ей сигнал, обрабатывает
//! почту и уходит в сон (`SLEEP`). Как и всякий нейрон, после пробуждения
//! она начинает с точки входа — состояние между «вспышками» не хранит,
//! кроме весов синапсов, которые ведёт ядро.

#![no_std]
#![no_main]

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, AtomicUsize, Ordering};

/// Статика программы живёт в регионе Ring 3 и не перезагружается между
/// «вспышками» нейрона — это единственная память Коры между пробуждениями.
static AWAKE_REPORTED: AtomicBool = AtomicBool::new(false);
static LINE_MARKER: u8 = 0;

/// Метка сборки программы: задаётся при компиляции (`PMOS_PROGRAM_TAG=...`),
/// по умолчанию — «awake». Так одна и та же программа, собранная с другой
/// меткой, узнаваема в serial-логе: сценарий `programs` записывает её на
/// диск без пересборки ядра и проверяет, что исполняется именно она.
const TAG: &str = match option_env!("PMOS_PROGRAM_TAG") {
    Some(tag) => tag,
    None => "awake",
};

// Номера syscall и коды ошибок — как в syscall.rs ядра.
const NR_RECV: u64 = 2;
const NR_YIELD: u64 = 3;
const NR_SLEEP: u64 = 4;
const NR_REQUEST: u64 = 5;
const NR_ENERGY: u64 = 6;
const NR_ME: u64 = 7;
const ERR_NO_ENERGY: u64 = u64::MAX - 2;

// Действия Ствола.
const ACTION_UART_WRITE: u32 = 1;
const ACTION_DISK_READ: u32 = 2;
/// «Прощупать» сектор мира: status 0 — там награда (метка `PM`), 1 — нет.
const ACTION_PROBE: u32 = 3;
/// Запомнить / вспомнить блок памяти программы на диске мозга (20 байт).
const ACTION_MEM_SAVE: u32 = 4;
const ACTION_MEM_LOAD: u32 = 5;

// Типы сигналов (ipc.rs ядра).
const SIG_DATA: u32 = 0;
const SIG_STEM_REPLY: u32 = 12;

/// Нейрон Коры Ring 3 и органы чувств (sensors.rs ядра).
const ME: u32 = 7;
const ORGAN_COM1: u8 = 3;

// ── Этап VIII: обучение с подкреплением ──────────────────────────────────────
//
// Стимул `t` по COM1 — «проба»: Кора выбирает одно из ACTIONS действий
// (PROBE секторов мира WORLD_BASE..) и просит Ствол исполнить его. Исход
// (награда / нет награды) меняет оценку ценности действия; выученная
// политика хранится на диске мозга и переживает перезагрузку.

/// Мир Коры — секторы загрузочного диска; награду даёт только «помеченный».
const WORLD_BASE: u32 = 1000;
const ACTIONS: usize = 4;
/// Награда в формате ценности (6 дробных бит): +1.0 / −1.0.
const REWARD: i32 = 64;

/// Оценка ценности каждого действия (q6, со знаком): скользящее среднее
/// наград с шагом 1/2. 0 — «не знаю». Живёт в статике региона Ring 3 и
/// переживает «вспышки» нейрона; на перезагрузку — уходит на диск (MEM_SAVE).
static VALUE: [AtomicI32; ACTIONS] = [const { AtomicI32::new(0) }; ACTIONS];
static TRIALS: AtomicU16 = AtomicU16::new(0);
/// Какое действие попытать следующим, пока все известные не дают награды.
static NEXT_EXPLORE: AtomicUsize = AtomicUsize::new(0);
/// Выученная политика уже «вспомнена» с диска (или диска нет) — можно действовать.
static POLICY_READY: AtomicBool = AtomicBool::new(false);

/// `SynapseMessage` ядра (repr(C), 48 байт).
#[repr(C)]
#[derive(Clone, Copy)]
struct Msg {
    source: u32,
    target: u32,
    signal: u32,
    priority: u32,
    payload: [u8; 32],
}

/// Ответ Ствола (`syscall::Reply`).
#[repr(C)]
#[derive(Clone, Copy)]
struct Reply {
    status: u32,
    arg: u32,
    data: [u8; 24],
}

impl Reply {
    /// Номер действия, на которое пришёл ответ (`data[20..24]`).
    fn action(&self) -> u32 {
        u32::from_le_bytes(core::array::from_fn(|i| self.data[20 + i]))
    }
}

#[inline]
fn syscall3(nr: u64, a: u64, b: u64, c: u64) -> u64 {
    let ret: u64;
    unsafe {
        asm!("int 0x80",
             in("rax") nr, in("rcx") a, in("rdx") b, in("r8") c,
             lateout("rax") ret,
             options(nostack));
    }
    ret
}

fn current_cpl() -> u64 {
    let cs: u16;
    unsafe {
        asm!("mov {v:r}, cs", v = out(reg) cs, options(nomem, nostack, preserves_flags));
    }
    (cs & 3) as u64
}

/// Попросить Ствол напечатать строку в serial-консоль (действие Ring 0).
///
/// Текст передаётся внутри запроса, кусками по 24 байта: ядро не читает
/// память пользователя после возврата из syscall (буфер мог быть перезаписан).
const CHUNK: usize = 24;

/// Попросить Ствол (Ring 0) исполнить действие: `arg` и до 24 байт данных
/// уходят внутри запроса. `data[0]` — орган, чей сигнал вызвал запрос,
/// `data[1]` — байт стимула (0 — стимула не было). Возврат `ERR_NO_ENERGY` —
/// лимбическая система отказала: энергии меньше цены действия.
fn stem_request(action: u32, arg: u32, data: &[u8]) -> u64 {
    let mut req = [0u8; 32];
    req[0..4].copy_from_slice(&action.to_le_bytes());
    req[4..8].copy_from_slice(&arg.to_le_bytes());
    let n = data.len().min(CHUNK);
    req[8..8 + n].copy_from_slice(&data[..n]);
    syscall3(NR_REQUEST, action as u64, arg as u64, &req as *const _ as u64)
}

fn print(s: &str) -> u64 {
    let mut result = 0;
    for chunk in s.as_bytes().chunks(CHUNK) {
        result = stem_request(ACTION_UART_WRITE, chunk.len() as u32, chunk);
    }
    result
}

fn disk_read(lba: u32) -> u64 {
    stem_request(ACTION_DISK_READ, lba, &[ORGAN_COM1]) // орган — для обучения путей
}

fn energy() -> u64 {
    syscall3(NR_ENERGY, 0, 0, 0)
}

/// Подождать энергию: уступить процессор, пока лимбическая система не
/// восстановит бюджет (по единице за тик таймера).
fn wait_energy(need: u64) {
    while energy() < need {
        syscall3(NR_YIELD, 0, 0, 0);
    }
}

/// Один опыт: выбрать действие и попросить Ствол «прощупать» его сектор.
/// Выбор — по выученной ценности: лучшее из известных, а пока ни одно из
/// известных действий награды не даёт — по очереди ещё не исследованные.
fn trial() {
    wait_energy(10); // цена PROBE
    let mut best = 0;
    for a in 1..ACTIONS {
        if VALUE[a].load(Ordering::Relaxed) > VALUE[best].load(Ordering::Relaxed) {
            best = a;
        }
    }
    let a = if VALUE[best].load(Ordering::Relaxed) > 0 {
        best
    } else {
        NEXT_EXPLORE.fetch_add(1, Ordering::Relaxed) % ACTIONS
    };
    stem_request(ACTION_PROBE, WORLD_BASE + a as u32, &[ORGAN_COM1, b't']);
}

/// Исход опыта: награда (+1) или её отсутствие (−1). Ценность действия —
/// скользящее среднее наград, поэтому одна неудача ещё не стирает выученное.
fn learn(reply: &Reply) {
    let a = reply.arg.wrapping_sub(WORLD_BASE) as usize;
    if a >= ACTIONS {
        return;
    }
    let r = if reply.status == 0 { REWARD } else { -REWARD };
    let v = VALUE[a].load(Ordering::Relaxed);
    VALUE[a].store((r + v) / 2, Ordering::Relaxed);
    let n = TRIALS.fetch_add(1, Ordering::Relaxed) + 1;
    wait_energy(15); // отчёт — два куска по 24 байта
    let mut line = Line::new();
    line.push("cortex trial ").num(n as u64).push(": a=").num(a as u64);
    line.push(if r > 0 { " r=+1 v=[" } else { " r=-1 v=[" });
    for (i, value) in VALUE.iter().enumerate() {
        if i > 0 {
            line.push(" ");
        }
        line.signed(value.load(Ordering::Relaxed));
    }
    line.push("]");
    print(line.finish());
    if r > 0 {
        policy_save();
    }
}

/// Блок памяти программы (20 байт): `PM`, версия 1, ценности действий
/// (4 × i16), число опытов (u16). Это «запомненная» политика Коры.
const POLICY_BLOCK: usize = 20;

fn policy_save() {
    let mut data = [0u8; 2 + POLICY_BLOCK];
    data[0] = ORGAN_COM1;
    data[1] = b't';
    data[2] = b'P';
    data[3] = b'M';
    data[4] = 1;
    for (i, value) in VALUE.iter().enumerate() {
        let raw = (value.load(Ordering::Relaxed) as i16).to_le_bytes();
        data[5 + 2 * i..7 + 2 * i].copy_from_slice(&raw);
    }
    data[13..15].copy_from_slice(&TRIALS.load(Ordering::Relaxed).to_le_bytes());
    wait_energy(8); // цена MEM_SAVE
    stem_request(ACTION_MEM_SAVE, 0, &data);
}

/// Ответ Ствола на MEM_LOAD: применить запомненную политику и провести
/// отложенный опыт. Пустая или чужая ячейка — свежая политика (все нули).
fn policy_loaded(reply: &Reply) {
    // Политика вспомнена (или диска нет — тогда она свежая): дальше Кора
    // учится по памяти региона, а с диска читает только после перезагрузки.
    POLICY_READY.store(true, Ordering::Relaxed);
    if reply.status == 0 {
        let block = &reply.data[..POLICY_BLOCK];
        if block[0] == b'P' && block[1] == b'M' && block[2] == 1 {
            for (i, value) in VALUE.iter().enumerate() {
                value.store(i16::from_le_bytes([block[3 + 2 * i], block[4 + 2 * i]]) as i32, Ordering::Relaxed);
            }
            TRIALS.store(u16::from_le_bytes([block[11], block[12]]), Ordering::Relaxed);
        }
    }
    trial();
}

/// Собирает строку отчёта в буфере на стеке (числа — десятичные).
struct Line {
    buf: [u8; 160],
    len: usize,
}

impl Line {
    fn new() -> Self {
        Self { buf: [0; 160], len: 0 }
    }
    fn push(&mut self, text: &str) -> &mut Self {
        for &b in text.as_bytes() {
            if self.len < self.buf.len() - 1 {
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
        self
    }
    fn signed(&mut self, v: i32) -> &mut Self {
        if v < 0 {
            self.push("-");
        }
        self.num(v.unsigned_abs() as u64)
    }
    fn num(&mut self, mut v: u64) -> &mut Self {
        let mut digits = [0u8; 20];
        let mut i = 20;
        loop {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        for &b in &digits[i..] {
            self.buf[self.len] = b;
            self.len += 1;
        }
        self
    }
    fn finish(&mut self) -> &str {
        self.push("\r\n");
        unsafe { core::str::from_utf8_unchecked(&self.buf[..self.len]) }
    }
}

/// Энергия, нужная на «вспышку»: чтение сектора (10) + отчёт (3 куска по 5).
const FLASH_COST: u64 = 25;

/// Обработать сообщение из своего ящика.
fn handle(msg: &Msg) {
    if msg.signal == SIG_STEM_REPLY {
        let reply: Reply = unsafe { core::ptr::read_unaligned(msg.payload.as_ptr() as *const Reply) };
        // Ответ на печать не требует реакции — иначе Кора отвечает на
        // собственные ответы, и контур замыкается сам на себя.
        match reply.action() {
            // Отчёт — только если энергии хватает на него целиком: иначе Кора
            // молчит до следующего пробуждения (энергия восстановится).
            ACTION_DISK_READ if energy() >= FLASH_COST - 10 => {
                let sig = reply.data[0] == 0x55 && reply.data[1] == 0xAA;
                let mut line = Line::new();
                line.push("user cortex: stem read sector, status=").num(reply.status as u64);
                line.push(if sig { ", mbr signature ok" } else { ", mbr signature BAD" });
                print(line.finish());
            }
            // Этап VIII: исход опыта → обучение; ответ MEM_LOAD → политика.
            ACTION_PROBE => learn(&reply),
            ACTION_MEM_LOAD => policy_loaded(&reply),
            _ => {}
        }
        return;
    }
    if msg.signal != SIG_DATA || msg.payload[1] != ORGAN_COM1 {
        return; // LifePulse и прочее — не для Коры
    }
    let byte = msg.payload[2];
    // `X` по COM1 — тест изоляции: прочитать память ядра из Ring 3.
    // Ожидаемый результат — #PF, перехваченный рефлексом Ствола: этот
    // нейрон перезапустится, ядро продолжит работать.
    if byte == b'X' {
        print("user cortex: reading kernel address 0x1000 from Ring 3 (expect page fault)\r\n");
        let kernel_addr = 0x1000usize;
        let _ = unsafe { core::ptr::read_volatile(kernel_addr as *const u64) };
        print("user cortex: kernel read succeeded: ISOLATION BROKEN\r\n");
        return;
    }
    // `B` — серия из 30 чтений диска подряд: лимбическая оценка должна
    // отказать, когда энергия кончится, и снова пропускать по мере восстановления.
    if byte == b'B' {
        // Серия запросов без оглядки на энергию: лимбическая оценка начнёт
        // отказывать, когда бюджет исчерпан. Отчёт умещается в один кусок
        // (24 байта); пока энергии не хватает даже на него, Кора уступает
        // процессор и ждёт — энергия восстанавливается со временем.
        let mut ok = 0u64;
        let mut refused = 0u64;
        for _ in 0..30 {
            if disk_read(0) == ERR_NO_ENERGY {
                refused += 1;
            } else {
                ok += 1;
            }
        }
        while energy() < 5 {
            syscall3(NR_YIELD, 0, 0, 0);
        }
        let mut line = Line::new();
        line.push("burst ok=").num(ok).push(" ref=").num(refused);
        print(line.finish());
        return;
    }
    // `N` — тест NX: попытка исполнить код со стека (страница NX).
    if byte == b'N' {
        print("user cortex: jumping to stack code (expect page fault)\r\n");
                let mut code = [0xC3u8; 16]; // ret
        let ptr: u64 = &code as *const _ as u64;
        let f: extern "C" fn() = unsafe { core::ptr::read(&ptr as *const u64 as *const extern "C" fn()) };
        f();
        print("user cortex: stack code executed: NX NOT ENFORCED\r\n");
        return;
    }
    // `t` — проба (Этап VIII): Кора действует в мире и учится на исходе.
    // Первая проба после пробуждения — «вспомнить» выученную политику
    // (MEM_LOAD); сам опыт откладывается до ответа Ствола. Учится только
    // нейрон 7: одна политика — один ученик.
    if byte == b't' {
        if syscall3(NR_ME, 0, 0, 0) != ME as u64 {
            return;
        }
        if !POLICY_READY.load(Ordering::Relaxed) {
            wait_energy(8); // цена MEM_LOAD
            if stem_request(ACTION_MEM_LOAD, 0, &[ORGAN_COM1, b't']) == 0 {
                return; // опыт — в обработчике ответа (policy_loaded)
            }
            POLICY_READY.store(true, Ordering::Relaxed); // Ствол отказал — свежая политика
        }
        trial();
        return;
    }
    // Любой другой байт — «вспышка» Коры: попросить Ствол прочитать
    // загрузочный сектор (LBA 0) и доложить. Лимбическая оценка: если энергии
    // меньше, чем нужно на запрос и отчёт, Кора просто ждёт (энергия
    // восстанавливается со временем) — а не шлёт запрос, который отклонят.
    if energy() < FLASH_COST {
        return;
    }
    disk_read(0);
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    if !AWAKE_REPORTED.swap(true, Ordering::Relaxed) {
        let mut line = Line::new();
        line.push("user cortex ").num(syscall3(NR_ME, 0, 0, 0)).push(": ").push(TAG).push(", CPL=").num(current_cpl());
        print(line.finish());
    }
    loop {
        let mut msg = Msg { source: 0, target: 0, signal: 0, priority: 0, payload: [0; 32] };
        let got = syscall3(NR_RECV, &mut msg as *mut Msg as u64, 0, 0);
        if got == 1 {
            handle(&msg);
            continue;
        }
        // Почта пуста — спать до следующего сигнала. После `SLEEP` поток
        // переключается и возобновляется только новой точкой входа.
        syscall3(NR_SLEEP, 0, 0, 0);
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
