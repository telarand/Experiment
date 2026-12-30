//! Журнал нейронов (Этап IX): диагностика из нейронов не пишет в консоль
//! напрямую, а копится в кольцевом буфере строк; их выводит главная нить
//! (`main`) в своих точках вывода. Причина: программа Коры Ring 3 печатает
//! строку несколькими запросами к Стволу, и запись из другого нейрона между
//! кусками разрезала бы её (в serial-логе строки должны оставаться целыми).
//!
//! Писатель не ждёт: буфер занят — строка теряется (диагностика не должна
//! останавливать мозг). Читает только главная нить.

use core::sync::atomic::{AtomicUsize, Ordering};
use spin::Mutex;

const SLOTS: usize = 64;
const WIDTH: usize = 96;
const NONE: [u8; WIDTH] = [0; WIDTH];

static LINES: Mutex<[[u8; WIDTH]; SLOTS]> = Mutex::new([NONE; SLOTS]);
static READ: AtomicUsize = AtomicUsize::new(0);
static WRITE: AtomicUsize = AtomicUsize::new(0);

/// Собранная строка: нули в конце — конец строки (числа беззнаковые).
pub struct Line {
    buf: [u8; WIDTH],
    len: usize,
}

impl Line {
    pub fn new() -> Self {
        Self { buf: NONE, len: 0 }
    }
    pub fn push(&mut self, s: &str) -> &mut Self {
        for &b in s.as_bytes() {
            if self.len < WIDTH {
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
        self
    }
    pub fn num(&mut self, mut v: u64) -> &mut Self {
        let mut digits = [0u8; 20];
        let mut i = digits.len();
        loop {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        for &b in &digits[i..] {
            self.push(core::str::from_utf8(&[b]).unwrap_or(""));
        }
        self
    }
}

/// Записать строку, собранную в `f`, в журнал (без ожидания).
pub fn emit(f: impl FnOnce(&mut Line)) {
    let mut guard = match LINES.try_lock() {
        Some(g) => g,
        None => return,
    };
    let mut line = Line::new();
    f(&mut line);
    let idx = WRITE.load(Ordering::Relaxed);
    guard[idx % SLOTS] = line.buf;
    WRITE.store(idx + 1, Ordering::Relaxed);
}

/// Выдать все накопившиеся строки в порядке записи.
pub fn drain(mut out: impl FnMut(&str)) {
    let guard = LINES.lock();
    while READ.load(Ordering::Relaxed) != WRITE.load(Ordering::Relaxed) {
        let idx = READ.fetch_add(1, Ordering::Relaxed);
        let buf = &guard[idx % SLOTS];
        let len = buf.iter().position(|&b| b == 0).unwrap_or(WIDTH);
        if let Ok(s) = core::str::from_utf8(&buf[..len]) {
            out(s);
        }
    }
}
