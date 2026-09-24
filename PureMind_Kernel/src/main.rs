#![no_std]
#![no_main]

use uefi::prelude::*;
use core::fmt::Write;

#[entry]
fn main(_image_handle: Handle, mut system_table: SystemTable<Boot>) -> Status {
    // Инициализируем сервисы UEFI
    uefi_services::init(&mut system_table).unwrap();

    // Получаем доступ к стандартному выводу UEFI
    let stdout = system_table.stdout();
    
    // Выводим сообщение через интерфейс UEFI
    stdout.clear();
    // Теперь, когда trait Write в области видимости, write_fmt будет работать
    let _ = stdout.write_fmt(format_args!("Hello, Pure Mind OS! (UEFI Mode)\r\n"));
    let _ = stdout.write_fmt(format_args!("Kernel successfully awake.\r\n"));

    // Чтобы QEMU не закрыл окно сразу, входим в бесконечный цикл
    loop {}
}
