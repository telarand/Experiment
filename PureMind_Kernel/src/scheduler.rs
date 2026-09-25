//! Планировщик «Лимбик» (Limbic Scheduler)
//! Модуль отвечает за управление потоками исполнения и распределение процессорного времени
//! на основе «веса» (приоритета) каждого нейрона.

use core::ptr;
use crate::ipc::NeuronId;

/// Состояние потока исполнения
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    Ready,      // Готов к выполнению
    Running,    // Выполняется в данный момент
    Sleeping,   // Ожидает сообщения или события
    Terminated, // Завершен
}

/// Контекст потока
/// Теперь содержит только указатель на стек. Остальные регистры (rbp, rbx, r12-r15)
/// сохраняются в самом стеке при переключении.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ThreadContext {
    pub rsp: usize,
}

/// Описание потока (Thread Control Block)
pub struct Thread {
    pub id: NeuronId,
    pub context: ThreadContext,
    pub state: ThreadState,
    pub priority: u32,      // Текущий «вес» нейрона
    pub base_priority: u32, // Базовый вес (инстинкт)
    pub stack: &'static mut [u8], // Выделенная область памяти под стек
}

impl Thread {
    pub fn new(id: NeuronId, stack: &'static mut [u8], base_priority: u32, entry_point: usize) -> Self {
        let stack_bottom = stack.as_ptr() as usize;
        let stack_len = stack.len();
        
        // Подготовка стека для первого запуска (Stack Framing)
        // Стек растет вниз, поэтому записываем данные с конца
        let mut sp = stack_bottom + stack_len;

        // 1. Записываем RIP (адрес функции потока). 
        // Инструкция 'ret' в switch_context заберет этот адрес.
        sp -= 8;
        unsafe { ptr::write(sp as *mut usize, entry_point) };

        // 2. Записываем заглушки для регистров, которые pop-нет switch_context:
        // rbp, rbx, r12, r13, r14, r15 (всего 6 регистров по 8 байт)
        for _ in 0..6 {
            sp -= 8;
            unsafe { ptr::write(sp as *mut usize, 0) };
        }

        Self {
            id,
            context: ThreadContext {
                rsp: sp,
            },
            state: ThreadState::Ready,
            priority: base_priority,
            base_priority,
            stack,
        }
    }
}

/// Основной планировщик «Лимбик»
pub struct LimbicScheduler {
    pub threads: [Option<Thread>; 4],
    pub current_thread: usize,
}

impl LimbicScheduler {
    pub const fn new() -> Self {
        Self {
            threads: [const { None }; 4],
            current_thread: 0,
        }
    }

    /// Добавление нового нейрона в систему
    pub fn add_thread(&mut self, thread: Thread) -> Result<(), &'static str> {
        let id = thread.id;
        if id >= 4 {
            return Err("Too many neurons");
        }
        self.threads[id as usize] = Some(thread);
        Ok(())
    }

    /// Выбор следующего потока на основе максимального веса (приоритета)
    pub fn pick_next_thread(&mut self) -> Option<usize> {
        let mut best_thread = None;
        let mut max_priority = 0;

        for (id, thread_opt) in self.threads.iter().enumerate() {
            if let Some(thread) = thread_opt {
                if thread.state == ThreadState::Ready || thread.state == ThreadState::Running {
                    if thread.priority > max_priority {
                        max_priority = thread.priority;
                        best_thread = Some(id);
                    }
                }
            }
        }
        best_thread
    }
}
