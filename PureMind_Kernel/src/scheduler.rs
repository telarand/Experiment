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
/// Теперь содержит все необходимые регистры для сохранения состояния.
/// Сохранение происходит в структуру, а не в стек, что делает систему
/// устойчивой к ошибкам выравнивания и переполнению стека.
/// rflags включён для сохранения флагов процессора (включая IF) при переключении.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ThreadContext {
    pub rsp: usize,
    pub rbp: usize,
    pub rbx: usize,
    pub r12: usize,
    pub r13: usize,
    pub r14: usize,
    pub r15: usize,
    pub rflags: usize,
}

/// Описание потока (Thread Control Block)
pub struct Thread {
    pub id: NeuronId,
    pub context: ThreadContext,
    pub state: ThreadState,
    pub priority: u32,      // Текущий «вес» нейрона
    pub base_priority: u32, // Базовый вес (инстинкт)
    pub stack: &'static mut [u8], // Выделенная область памяти под стек
    pub last_pulse: u64,    // Последний зарегистрированный импульс жизни
    pub entry_point: usize,  // Точка входа для рестарта
}

impl Thread {
    pub fn new(id: NeuronId, stack: &'static mut [u8], base_priority: u32, entry_point: usize) -> Self {
        let stack_bottom = stack.as_ptr() as usize;
        let stack_len = stack.len();

        // Подготовка стека: теперь нам нужен только RIP для первого прыжка
        let mut sp = stack_bottom + stack_len;
        sp &= !0xF; // Выравнивание по 16 байт
        
        sp -= 8;
        unsafe { ptr::write(sp as *mut usize, entry_point) };

        Self {
            id,
            context: ThreadContext {
                rsp: sp,
                rbp: 0,
                rbx: 0,
                r12: 0,
                r13: 0,
                r14: 0,
                r15: 0,
                rflags: 0,
            },
            state: ThreadState::Ready,
            priority: base_priority,
            base_priority,
            stack,
            last_pulse: 0,
            entry_point,
        }
    }
}

/// Основной планировщик «Лимбик»
pub struct LimbicScheduler {
    pub threads: [Option<Thread>; 4],
    pub current_thread: usize,
    pub global_ticks: u64,
}

impl LimbicScheduler {
    pub const fn new() -> Self {
        Self {
            threads: [const { None }; 4],
            current_thread: 0,
            global_ticks: 0,
        }
    }

    pub fn add_thread(&mut self, thread: Thread) -> Result<(), &'static str> {
        let id = thread.id;
        if id >= 4 {
            return Err("Too many neurons");
        }
        self.threads[id as usize] = Some(thread);
        Ok(())
    }

    pub fn wake_up(&mut self, id: NeuronId) {
        if let Some(thread) = self.threads[id as usize].as_mut() {
            thread.state = ThreadState::Ready;
        }
    }

    pub fn sleep(&mut self, id: NeuronId) {
        if let Some(thread) = self.threads[id as usize].as_mut() {
            thread.state = ThreadState::Sleeping;
        }
    }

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

    pub unsafe fn schedule(&mut self, old_rsp: *mut usize) {
        self.global_ticks += 1;

        if let Some(current) = self.threads[self.current_thread].as_mut() {
            current.context.rsp = *old_rsp;
            current.state = ThreadState::Ready;
            current.last_pulse = self.global_ticks;

            if current.priority > current.base_priority {
                current.priority -= 1;
            }
        }

        if let Some(next_id) = self.pick_next_thread() {
            self.current_thread = next_id;
            let next_ctx = self.threads[next_id].as_ref().unwrap().context;

            if let Some(next_thread) = self.threads[next_id].as_mut() {
                next_thread.state = ThreadState::Running;
            }

            crate::switch_context(old_rsp, &next_ctx);
        }
    }

    pub fn check_homeostasis(&mut self) {
        const HEARTBEAT_TIMEOUT: u64 = 2;

        for id in 0..4 {
            if let Some(thread) = self.threads[id].as_mut() {
                if thread.state != ThreadState::Terminated {
                    let delta = self.global_ticks.saturating_sub(thread.last_pulse);

                    if delta > HEARTBEAT_TIMEOUT {
                        // Рефлексивный рестарт нейрона
                        let reset_entry = crate::noop_task as *const () as usize;
                        let stack_bottom = thread.stack.as_ptr() as usize;
                        let stack_len = thread.stack.len();

                        let mut sp = (stack_bottom + stack_len) & !0xF;
                        sp -= 8;
                        unsafe { core::ptr::write(sp as *mut usize, reset_entry) };

                        thread.context.rsp = sp;
                        thread.context.rbp = 0;
                        thread.context.rbx = 0;
                        thread.context.r12 = 0;
                        thread.context.r13 = 0;
                        thread.context.r14 = 0;
                        thread.context.r15 = 0;
                        thread.context.rflags = 0;

                        thread.state = ThreadState::Ready;
                        thread.last_pulse = self.global_ticks;
                        thread.priority = thread.base_priority;
                    }
                }
            }
        }
    }
}
