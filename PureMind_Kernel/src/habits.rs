//! Базальные ганглии: привычки — выученные автоматизмы (Этап VIII, WP-29).
//!
//! Когда Кора несколько раз подряд отвечает на один и тот же стимул одним и
//! тем же действием и получает награду, связка «стимул → действие» становится
//! привычкой: следующий такой же стимул Таламус передаёт не Коре, а прямо
//! Стволу. Привычка дешевле «вспышки» Коры (не тратит её энергию) и быстрее;
//! пока она приводит к награде — укрепляется, перестала — слабеет и, опустившись
//! ниже порога, угасает: тогда стимул снова уходит Коре, и та переучивается.
//!
//! Как и веса синапсов, привычки сохраняются на диск мозга при «сне»
//! (`memory::save`): это долговременная процедурная память.

use crate::syscall::{Request, execute};

/// Сколько успешных исполнений подряд образуют привычку.
pub const FORM_AT: u8 = 6;
const MAX_STRENGTH: u8 = 9;
/// Насколько слабеет привычка за одно неисполнение (двух неудач подряд
/// хватает, чтобы угасла свежая привычка; одна — нет: привычки инертны).
const FAIL_PENALTY: u8 = 2;
const MAX_HABITS: usize = 8;

/// Метка «награждённого» сектора мира: её ищет действие `PROBE`.
pub const WORLD_MARK: &[u8; 2] = b"PM";

#[derive(Clone, Copy, PartialEq, Eq)]
struct Habit {
    organ: u8,
    stim: u8,
    strength: u8,
    action: u32,
    arg: u32,
}

const EMPTY: Habit = Habit { organ: 0, stim: 0, strength: 0, action: 0, arg: 0 };

static HABITS: spin::Mutex<[Habit; MAX_HABITS]> = spin::Mutex::new([EMPTY; MAX_HABITS]);

fn find(table: &[Habit; MAX_HABITS], organ: u8, stim: u8) -> Option<usize> {
    table.iter().position(|h| *h != EMPTY && h.organ == organ && h.stim == stim)
}

fn say(prefix: &str, organ: u8, stim: u8, action: u32, arg: u32, suffix: &str) {
    crate::console::uart_write_str(prefix);
    crate::console::uart_write_str("organ=");
    crate::console::uart_write_dec(organ as u64);
    crate::console::uart_write_str(" stim=0x");
    crate::console::uart_write_hex(stim as u64);
    crate::console::uart_write_str(" action=");
    crate::console::uart_write_dec(action as u64);
    crate::console::uart_write_str(" arg=");
    crate::console::uart_write_dec(arg as u64);
    crate::console::uart_write_str(suffix);
}

/// Записать силу привычки после исхода `success` и вернуть, сформировалась ли
/// она на этом шаге.
fn reinforce(table: &mut [Habit; MAX_HABITS], organ: u8, stim: u8, action: u32, arg: u32, success: bool) -> Option<(bool, u8)> {
    let slot = match find(table, organ, stim) {
        Some(i) => {
            if table[i].action != action || table[i].arg != arg {
                // Кора сменила поведение: учим новую связку с нуля.
                table[i] = Habit { organ, stim, action, arg, strength: u8::from(success) };
            } else if success {
                table[i].strength = table[i].strength.saturating_add(1).min(MAX_STRENGTH);
            } else {
                table[i].strength = table[i].strength.saturating_sub(1);
            }
            i
        }
        None => {
            let i = table.iter().position(|h| *h == EMPTY)?;
            table[i] = Habit { organ, stim, action, arg, strength: u8::from(success) };
            i
        }
    };
    let before = table[slot].strength;
    // Сформировалась — если ровно дошла до порога на этом успехе.
    Some((success && before == FORM_AT, before))
}

/// Кора ответила на стимул `(organ, stim)` действием `(action, arg)`;
/// `success` — привело ли оно к награде (status 0).
pub fn observe(organ: u8, stim: u8, action: u32, arg: u32, success: bool) {
    let (formed, _) = {
        let mut table = HABITS.lock();
        reinforce(&mut table, organ, stim, action, arg, success).unwrap_or((false, 0))
    };
    if formed {
        say("habit formed: ", organ, stim, action, arg, "\r\n");
    }
}

/// Стимул пришёл в Кору ядра. Если на него есть сформированная привычка —
/// исполнить её Стволом и вернуть `true`: Кору будить не нужно. Возврат
/// `false` — привычки нет или она только что угасла, стимул уходит Коре.
pub fn serve(organ: u8, stim: u8) -> bool {
    let act = {
        let table = HABITS.lock();
        match find(&table, organ, stim) {
            Some(i) if table[i].strength >= FORM_AT => Some((table[i].action, table[i].arg)),
            _ => None,
        }
    };
    let Some((action, arg)) = act else { return false };
    let mut data = [0u8; 24];
    data[0] = organ;
    data[1] = stim;
    let reply = execute(&Request { action, arg, data }, 0);
    let success = reply.status == 0;
    if success {
        // Успех по сигналу органа укрепляет его путь — как и для запроса Коры.
        crate::memory::reinforce_organ(organ as u32);
    }
    // Исход привычки — тоже исход для лимбической системы.
    crate::limbic::reward(if success { 1 } else { -1 });
    let (strength, broken) = {
        let mut table = HABITS.lock();
        let i = find(&table, organ, stim).unwrap_or(0);
        if success {
            table[i].strength = table[i].strength.saturating_add(1).min(MAX_STRENGTH);
        } else {
            table[i].strength = table[i].strength.saturating_sub(FAIL_PENALTY);
        }
        (table[i].strength, table[i].strength < FORM_AT)
    };
    say("habit: ", organ, stim, action, arg, if success { " ok" } else { " FAILED" });
    crate::console::uart_write_str(" (strength ");
    crate::console::uart_write_dec(strength as u64);
    crate::console::uart_write_str(")\r\n");
    if broken {
        say("habit broken: ", organ, stim, action, arg, " - back to cortex\r\n");
    }
    !broken
}

/// Число привычек (записей с ненулевой силой).
pub fn count() -> usize {
    HABITS.lock().iter().filter(|h| **h != EMPTY && h.strength > 0).count()
}

// ── Долговременная память: сектор 2 диска мозга ─────────────────────────────
// "PMHAB" | число записей | по 16 байт: organ, stim, strength, 0, action u32, arg u32.

const SECTOR: u32 = 2;
const MAGIC: &[u8; 5] = b"PMHAB";

fn put32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn get32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(core::array::from_fn(|i| buf[off + i]))
}

/// Записать привычки на диск мозга. `false` — диска памяти нет.
pub fn save() -> bool {
    let table = HABITS.lock();
    let mut sector = [0u8; 512];
    sector[..5].copy_from_slice(MAGIC);
    let mut n = 0;
    for h in table.iter().filter(|h| **h != EMPTY && h.strength > 0) {
        let off = 16 + n * 16;
        sector[off] = h.organ;
        sector[off + 1] = h.stim;
        sector[off + 2] = h.strength;
        put32(&mut sector, off + 4, h.action);
        put32(&mut sector, off + 8, h.arg);
        n += 1;
    }
    sector[5] = n as u8;
    crate::sensors::write_sector(crate::memory::MEMORY_DISK_DEV, SECTOR, &sector)
}

/// Прочитать привычки с диска мозга.
pub fn load() -> Result<usize, &'static str> {
    let mut sector = [0u8; 512];
    if !crate::sensors::read_sector(crate::memory::MEMORY_DISK_DEV, SECTOR, &mut sector) {
        return Err("no memory disk");
    }
    if &sector[..5] != MAGIC {
        return Err("no saved habits");
    }
    let n = (sector[5] as usize).min(MAX_HABITS);
    let mut table = HABITS.lock();
    *table = [EMPTY; MAX_HABITS];
    for (i, slot) in table.iter_mut().take(n).enumerate() {
        let off = 16 + i * 16;
        *slot = Habit {
            organ: sector[off],
            stim: sector[off + 1],
            strength: sector[off + 2].min(MAX_STRENGTH),
            action: get32(&sector, off + 4),
            arg: get32(&sector, off + 8),
        };
    }
    Ok(n)
}
