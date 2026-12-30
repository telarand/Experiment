//! Консоль на прямом UART 0x3F8 (COM1).
//!
//! После отказа от `uefi-services` (а в дальнейшем — после ExitBootServices)
//! протокол ConOut прошивки мёртв. Единственный надёжный канал вывода —
//! последовательный порт 16550, доступный через I/O-порты независимо от
//! paging и Boot Services. OVMF настраивает COM1 на 115200 8N1.

/// Transmit Holding Register — порт 0x3F8 (запись байта для отправки).
const COM1_THR: u16 = 0x3F8;

/// Line Status Register — порт 0x3FD (чтение состояния линии).
const COM1_LSR: u16 = 0x3FD;

/// Бит 5 LSR: THR пуст — можно слать следующий байт.
const LSR_THR_EMPTY: u8 = 0x20;

/// Чтение порта I/O (1 байт).
///
/// SAFETY: порт должен существовать и допускать чтение; вызывается только
/// для COM1 (0x3FD), который в QEMU/OVMF настроен прошивкой.
unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    core::arch::asm!(
        "in al, dx",
        in("dx") port,
        out("al") value,
        options(nomem, nostack, preserves_flags),
    );
    value
}

/// Запись в порт I/O (1 байт).
///
/// SAFETY: порт должен существовать и допускать запись; вызывается только
/// для COM1 (0x3F8).
unsafe fn outb(port: u16, value: u8) {
    core::arch::asm!(
        "out dx, al",
        in("dx") port,
        in("al") value,
        options(nomem, nostack, preserves_flags),
    );
}

/// Отправить один байт в UART, дождавшись освобождения THR.
pub fn uart_write_byte(byte: u8) {
    // SAFETY: порты COM1 (0x3F8/0x3FD) существуют и настроены OVMF; запись
    // в THR при пустом буфере передатчика безопасна.
    unsafe {
        while inb(COM1_LSR) & LSR_THR_EMPTY == 0 {
            core::hint::spin_loop();
        }
        outb(COM1_THR, byte);
    }
}

/// Отправить строку байтов в UART.
pub fn uart_write_str(s: &str) {
    for b in s.bytes() {
        uart_write_byte(b);
    }
}

/// Отправить беззнаковое целое в десятичной записи (для аварийной диагностики).
pub fn uart_write_dec(mut value: u64) {
    // Максимум u64 — 20 цифр, плюс запас.
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for &b in &buf[i..] {
        uart_write_byte(b);
    }
}

/// Writer, реализующий `core::fmt::Write` поверх UART.
///
/// Подставляется вместо `system_table.stdout()`: все вызовы
/// `stdout.write_fmt(format_args!(...))` продолжают работать через трейт
/// `fmt::Write`, не меняя сигнатуры.
pub struct UartWriter;

impl UartWriter {
    /// На UART «очистки экрана» нет — печатаем пустую строку-разделитель.
    pub fn clear(&mut self) {
        uart_write_str("\r\n");
    }
}

impl core::fmt::Write for UartWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        uart_write_str(s);
        Ok(())
    }
}

/// Шестнадцатеричный вывод без `0x` — для адресов в аварийной диагностике.
pub fn uart_write_hex(value: u64) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut buf = [0u8; 16];
    let mut i = 16;
    let mut v = value;
    loop {
        i -= 1;
        buf[i] = DIGITS[(v & 0xF) as usize];
        v >>= 4;
        if v == 0 {
            break;
        }
    }
    for &b in &buf[i..] {
        uart_write_byte(b);
    }
}

/// Инициализация COM1: под OVMF её делает прошивка, под SeaBIOS — не всегда.
pub fn uart_init() {
    static INIT: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    if INIT.swap(true, core::sync::atomic::Ordering::Relaxed) {
        return;
    }
    unsafe {
        outb(0x3F9, 0x00); // IER = 0
        outb(0x3FB, 0x80); // DLAB = 1
        outb(0x3F8, 0x01); // divisor = 1 (115200)
        outb(0x3F9, 0x00);
        outb(0x3FB, 0x03); // 8N1, DLAB = 0
        outb(0x3FA, 0xC7); // FIFO
    }
}
