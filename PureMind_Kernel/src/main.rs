#![no_std]
#![no_main]

use core::arch::global_asm;

global_asm!(
    ".section .text",
    ".global switch_context",
    "switch_context:",
    "    push rbp",
    "    push rbx",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    mov [rdi], rsp", 
    "    mov rsp, [rsi]", 
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop rbx",
    "    pop rbp",
    "    ret"
);

mod ipc;
mod scheduler;

use uefi::prelude::*;
use core::fmt::Write;
use crate::ipc::{SynapseDispatcher, SynapseMessage, SignalType};
use crate::scheduler::{LimbicScheduler, Thread, ThreadState};

extern "C" {
    fn switch_context(old_rsp: *mut usize, new_rsp: *const usize);
}

#[entry]
fn main(_image_handle: Handle, mut system_table: SystemTable<Boot>) -> Status {
    uefi_services::init(&mut system_table).unwrap();

    let stdout = system_table.stdout();
    stdout.clear();
    let _ = stdout.write_fmt(format_args!("Hello, Pure Mind OS! (UEFI Mode)\r\n"));
    let _ = stdout.write_fmt(format_args!("Kernel successfully awake.\r\n"));

    // --- ТЕСТ МНОГОЗАДАЧНОСТИ ---
    let _ = stdout.write_fmt(format_args!("Starting Multitasking Test...\r\n"));

    // Выделяем стеки для потоков (статика, чтобы не пропали из памяти)
    static mut STACK1: [u8; 4096] = [0; 4096];
    static mut STACK2: [u8; 4096] = [0; 4096];

    // Определяем функции-задачи
    extern "C" fn task_a() {
        // В реальном ядре здесь был бы вызов планировщика для возврата
        // Но для первого теста просто печатаем и зацикливаемся
        // (внимание: так как нет полноценного планировщика, поток А не вернет управление сам)
        loop {
            // Мы не можем использовать stdout напрямую здесь без передачи ссылки,
            // поэтому для этого теста мы предполагаем, что имеем доступ к нему через статику
            // Но чтобы не усложнять, просто проверим факт перехода в функцию.
            break; 
        }
    }

    extern "C" fn task_b() {
        loop { break; }
    }

    unsafe {
        let t1 = Thread::new(0, &mut STACK1, 10, task_a as usize);
        let t2 = Thread::new(1, &mut STACK2, 10, task_b as usize);
        
        let mut current_rsp = 0usize; // Здесь будет храниться RSP главного потока
        let mut next_rsp = t1.context.rsp;

        let _ = stdout.write_fmt(format_args!("Switching to Task A...\r\n"));
        switch_context(&mut current_rsp, &next_rsp);
        
        // Если мы здесь — значит Task A завершилась или вернула управление
        let _ = stdout.write_fmt(format_args!("Returned from Task A.\r\n"));
    }

    let _ = stdout.write_fmt(format_args!("Multitasking Test Finished.\r\n"));

    loop {}
}
