//! Память мозга: сохранение и восстановление весов синапсов на диске.
//!
//! Без этого обучение — демонстрация: при перезагрузке все веса снова
//! равны 1. «Сон» (команда `S` по COM1) сбрасывает таблицу синапсов на
//! отдельный raw-диск («диск памяти», primary slave в QEMU); при загрузке
//! ядро ищет там сохранённое состояние и восстанавливает его.
//!
//! Формат (секторы по 512 байт, little-endian):
//!   сектор 0: "PMOSBRAIN" (9 байт) | версия (u32, offset 12) | число путей
//!             (u32, offset 16) | сумма u32 всей таблицы, контрольная сумма
//!             (u32, offset 20) | нули
//!   сектор 1: для каждого пути в порядке [`Path`]: вес (u32), число
//!             активаций (u32) — 8 байт на путь.
//! Повреждённый или чужой образ не восстанавливается — мозг просто начинает
//! с чистого состояния, ядро об этом сообщает.

use crate::ipc::{Path, PATH_COUNT};
use crate::sensors::{read_sector, write_sector};

/// Устройство диска памяти: primary slave (`-drive if=ide,index=1` в QEMU).
pub(crate) const MEMORY_DISK_DEV: u8 = 1;
const HEADER_SECTOR: u32 = 0;
const TABLE_SECTOR: u32 = 1;
const MAGIC: &[u8; 9] = b"PMOSBRAIN";
const VERSION: u32 = 1;

fn checksum(synapses: &[crate::ipc::SynapseWeight]) -> u32 {
    synapses
        .iter()
        .fold(0u32, |acc, s| {
            acc.wrapping_add(s.weight())
                .wrapping_add(s.activation_count())
                .wrapping_add(s.source_id)
                .wrapping_add(s.target_id)
        })
}

/// Записать таблицу синапсов на диск памяти. Возвращает число сохранённых путей.
pub fn save() -> Result<usize, &'static str> {
    let synapses = &crate::ipc::SYNAPSES;
    let mut header = [0u8; 512];
    header[..9].copy_from_slice(MAGIC);
    header[12..16].copy_from_slice(&VERSION.to_le_bytes());
    header[16..20].copy_from_slice(&(PATH_COUNT as u32).to_le_bytes());
    let sum = checksum(synapses);
    header[20..24].copy_from_slice(&sum.to_le_bytes());

    let mut table = [0u8; 512];
    for (i, s) in synapses.iter().take(64).enumerate() {
        table[i * 8..i * 8 + 4].copy_from_slice(&s.weight().to_le_bytes());
        table[i * 8 + 4..i * 8 + 8].copy_from_slice(&s.activation_count().to_le_bytes());
    }

    if !write_sector(MEMORY_DISK_DEV, HEADER_SECTOR, &header) {
        return Err("no memory disk");
    }
    if !write_sector(MEMORY_DISK_DEV, TABLE_SECTOR, &table) {
        return Err("write failed");
    }
    // Процедурная память — привычки (habits.rs), сектор 2 того же диска.
    if !crate::habits::save() {
        return Err("habits write failed");
    }
    Ok(synapses.len())
}

/// Размер блока памяти одной программы (то, что она может «запомнить»).
pub const PROGRAM_BLOCK: usize = 20;
const PROGRAM_SECTOR_BASE: u32 = 16;

/// Записать блок памяти программы `neuron` (нейрон 7 — сектор 16, 8 — 17).
/// `false` — диска памяти нет.
pub fn program_save(neuron: u32, block: &[u8; PROGRAM_BLOCK]) -> bool {
    let mut sector = [0u8; 512];
    sector[..PROGRAM_BLOCK].copy_from_slice(block);
    write_sector(MEMORY_DISK_DEV, PROGRAM_SECTOR_BASE + neuron.saturating_sub(7), &sector)
}

/// Прочитать блок памяти программы `neuron`. `None` — диска нет или чтение
/// не удалось.
pub fn program_load(neuron: u32) -> Option<[u8; PROGRAM_BLOCK]> {
    let mut sector = [0u8; 512];
    if !read_sector(MEMORY_DISK_DEV, PROGRAM_SECTOR_BASE + neuron.saturating_sub(7), &mut sector) {
        return None;
    }
    Some(core::array::from_fn(|i| sector[i]))
}

/// Прочитать таблицу с диска памяти в `synapses` (размер должен совпадать).
pub fn load() -> Result<usize, &'static str> {
    let synapses = &crate::ipc::SYNAPSES;
    let mut header = [0u8; 512];
    if !read_sector(MEMORY_DISK_DEV, HEADER_SECTOR, &mut header) {
        return Err("no memory disk");
    }
    if &header[..9] != MAGIC {
        return Err("no saved state");
    }
    let version = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
    let count = u32::from_le_bytes([header[16], header[17], header[18], header[19]]);
    let sum = u32::from_le_bytes([header[20], header[21], header[22], header[23]]);
    if version != VERSION || count as usize != PATH_COUNT {
        return Err("format mismatch");
    }
    let mut table = [0u8; 512];
    if !read_sector(MEMORY_DISK_DEV, TABLE_SECTOR, &mut table) {
        return Err("read failed");
    }
    for i in 0..PATH_COUNT {
        synapses[i].restore(
            u32::from_le_bytes([table[i * 8], table[i * 8 + 1], table[i * 8 + 2], table[i * 8 + 3]]),
            u32::from_le_bytes([table[i * 8 + 4], table[i * 8 + 5], table[i * 8 + 6], table[i * 8 + 7]]),
        );
    }
    if checksum(synapses) != sum {
        return Err("checksum mismatch");
    }
    Ok(synapses.len())
}

/// Строка-выжимка для диагностики: веса избранных путей.
pub fn summary() -> (u32, u32, u32, u32) {
    let synapses = &crate::ipc::SYNAPSES;
    (
        synapses[Path::StemToThalamus as usize].weight(),
        synapses[Path::ThalamusToCortex as usize].weight(),
        synapses[Path::Com1ToThalamus as usize].weight(),
        synapses[Path::UserCortexToStem as usize].weight(),
    )
}

/// Затухание при «сне»: путь, по которому не было ни одной активации с
/// предыдущего сна, слабеет на 1 (не ниже 1). Возвращает число затухших путей.
pub fn decay_unused() -> usize {
    static LAST_SEEN: [core::sync::atomic::AtomicU32; PATH_COUNT] =
        [const { core::sync::atomic::AtomicU32::new(0) }; PATH_COUNT];
    let mut decayed = 0;
    for (i, s) in crate::ipc::SYNAPSES.iter().enumerate() {
        if !s.plastic() {
            continue; // модуляторный вход (бодрствование) не забывается
        }
        let now = s.activation_count();
        let before = LAST_SEEN[i].swap(now, core::sync::atomic::Ordering::Relaxed);
        if now == before && s.weight() > 1 {
            s.decay();
            decayed += 1;
        }
    }
    decayed
}

/// Сон — консолидация (Этап IX): кратковременная память (следы активности
/// синапсов) переходит в долговременную эффективность — каждый путь со
/// свежим следом получает +50, след очищается. Возвращает число путей,
/// которые «запомнились».
pub fn consolidate() -> usize {
    crate::ipc::SYNAPSES.iter().filter(|s| s.consolidate()).count()
}

/// Конкуренция путей: действие, вызванное органом `organ`, завершилось
/// успешно. Путь «Таламус → Кора» этого органа получает бонус +50, пути
/// остальных органов слабеют на 25 (не ниже W_MIN): внимание смещается к
/// органу, который приносит результат.
pub fn reinforce_organ(organ: u32) {
    let cortex_path = match organ {
        crate::sensors::SENSOR_NEURON_ID => Path::ThalamusToCortexCom1,
        crate::sensors::KBD_NEURON_ID => Path::ThalamusToCortexKbd,
        crate::sensors::DISK_NEURON_ID => Path::ThalamusToCortexDisk,
        crate::sensors::NET_NEURON_ID => Path::ThalamusToCortexNet,
        _ => return,
    };
    crate::ipc::SYNAPSES[cortex_path as usize].bonus(crate::ipc::W_DECAY * 2);
    for other in [Path::ThalamusToCortexCom1, Path::ThalamusToCortexKbd,
                  Path::ThalamusToCortexDisk, Path::ThalamusToCortexNet] {
        if other != cortex_path {
            crate::ipc::SYNAPSES[other as usize].decay();
        }
    }
}
