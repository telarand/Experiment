//! Магазин программ Коры (WP-26): программы Ring 3 читаются с диска, а не
//! прошиваются в ядро.
//!
//! Область на системном диске («магазин навыков») начинается сектором
//! `STORE_LBA`: magic `PMOSPROG`, версия, число записей и таблица записей
//! по 64 байта — имя (32 байта, NUL-дополнено), LBA образа (u64), размер
//! (u32), CRC-32 образа (u32). Каждый образ лежит в своём слоте
//! `SLOT_SECTORS`. Таблица в памяти ядра (`ENTRIES`) заполняется один раз
//! при пробуждении Коры (`main.rs::start_user_cortex`).
//!
//! Испорченный или отсутствующий магазин — не авария: запись с неверным
//! CRC пропускается (мозг теряет один навык, а не все), а если не осталось
//! ни одного — Кора работает со встроенной копией программы. Формат пишет
//! `tools/mkdisk.py`, сценарий `programs` проверяет его снаружи: ядро не
//! пересобирается, меняется только образ на диске.

use crate::sensors::read_sector;

/// Первый сектор магазина на системном диске (ядро занимает LBA 64..1344).
pub const STORE_LBA: u32 = 2048;
pub const MAX_PROGRAMS: usize = 4;
const SLOT_SECTORS: u32 = 64;
pub const SLOT_BYTES: usize = SLOT_SECTORS as usize * 512;
const MAGIC: &[u8; 8] = b"PMOSPROG";
const VERSION: u32 = 1;
const ENTRY_BYTES: usize = 64;

/// Образы программ. Заполняются только в `init` (главная нить, до старта
/// программ Ring 3), дальше только читаются.
static mut IMAGES: [[u8; SLOT_BYTES]; MAX_PROGRAMS] = [[0; SLOT_BYTES]; MAX_PROGRAMS];
static mut ENTRIES: [(usize, [u8; 32]); MAX_PROGRAMS] = [(0, [0; 32]); MAX_PROGRAMS];
static COUNT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

fn rd32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn rd64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(core::array::from_fn(|i| b[off + i]))
}

/// CRC-32 (IEEE 802.3, без таблицы) — тот же многочлен, что `zlib.crc32`
/// в `mkdisk.py`.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// Прочитать магазин с устройства `dev`. Возвращает число целых записей;
/// `Err` — магазина нет или не осталось ни одной целой записи.
pub fn init(dev: u8) -> Result<usize, &'static str> {
    let mut hdr = [0u8; 512];
    if !read_sector(dev, STORE_LBA, &mut hdr) {
        return Err("read error");
    }
    if &hdr[..8] != MAGIC {
        return Err("no store");
    }
    if rd32(&hdr, 8) != VERSION {
        return Err("bad version");
    }
    let count = rd32(&hdr, 12) as usize;
    if count == 0 || count > MAX_PROGRAMS {
        return Err("bad count");
    }
    let mut n = 0usize;
    for i in 0..count {
        let e = 16 + i * ENTRY_BYTES;
        let name: [u8; 32] = core::array::from_fn(|k| hdr[e + k]);
        let lba = rd64(&hdr, e + 32);
        let len = rd32(&hdr, e + 40) as usize;
        let crc = rd32(&hdr, e + 44);
        let why = if len == 0 || len > SLOT_BYTES {
            Some("bad size")
        } else if lba + ((len + 511) / 512) as u64 > u32::MAX as u64 {
            Some("bad lba")
        } else if !load_image(dev, lba as u32, len, n) {
            Some("read error")
        } else if crc32(unsafe { &IMAGES[n][..len] }) != crc {
            Some("crc mismatch")
        } else {
            None
        };
        match why {
            Some(reason) => {
                crate::console::uart_write_str("programs: entry ");
                crate::console::uart_write_dec(i as u64);
                crate::console::uart_write_str(" skipped (");
                crate::console::uart_write_str(reason);
                crate::console::uart_write_str(")\r\n");
            }
            None => {
                unsafe { ENTRIES[n] = (len, name) };
                n += 1;
            }
        }
    }
    COUNT.store(n, core::sync::atomic::Ordering::Relaxed);
    if n == 0 {
        return Err("all entries damaged");
    }
    Ok(n)
}

/// Читать `len` байт образа с диска в слот `slot` по секторам.
fn load_image(dev: u8, lba: u32, len: usize, slot: usize) -> bool {
    let mut buf = [0u8; 512];
    for s in 0..(len + 511) / 512 {
        if !read_sector(dev, lba + s as u32, &mut buf) {
            return false;
        }
        unsafe { IMAGES[slot][s * 512..s * 512 + 512].copy_from_slice(&buf) };
    }
    true
}

/// Число программ из магазина (0 — магазин не прочитан).
pub fn count() -> usize {
    COUNT.load(core::sync::atomic::Ordering::Relaxed)
}

/// Образ программы для нейрона `i` (программы повторяются по кругу, если их
/// меньше, чем нейронов Коры). `None` — магазин не прочитан.
pub fn image(i: usize) -> Option<&'static [u8]> {
    let n = count();
    if n == 0 {
        return None;
    }
    let k = i % n;
    let (len, _) = unsafe { ENTRIES[k] };
    Some(unsafe { &IMAGES[k][..len] })
}

/// Имя программы для нейрона `i` (для диагностики).
pub fn name(i: usize) -> Option<&'static str> {
    let n = count();
    if n == 0 {
        return None;
    }
    let name = &unsafe { &ENTRIES[i % n] }.1;
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    core::str::from_utf8(&name[..end]).ok()
}
