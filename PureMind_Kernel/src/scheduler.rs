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
/// Содержит все регистры, которые switch_context сохраняет и восстанавливает
/// при переключении. rflags включён для сохранения IF (флага прерываний).
///
/// Порядок полей = порядок сохранения в ассемблерном switch_context; смещения
/// там захардкожены под эту раскладку (repr(C)):
///   rsp=0 rbp=8 rbx=16 rdi=24 rsi=32 r12=40 r13=48 r14=56 r15=64 rflags=72.
/// rdi/rsi нужны, потому что на цели Windows (MSVC ABI) они callee-saved.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ThreadContext {
    pub rsp: usize,
    pub rbp: usize,
    pub rbx: usize,
    pub rdi: usize,
    pub rsi: usize,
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

        // Стартовый кадр потока. switch_context делает `mov rsp, [ctx.rsp]`
        // и затем `ret`, выталкивающий адрес точки входа — поэтому entry_point
        // должен лежать ровно по адресу context.rsp. Сверху кладётся адрес
        // [`crate::thread_exit`]: когда сама задача отработает и сделает свой
        // `ret`, управление уйдёт в трамплин завершения, а не в мусор стека.
        let mut sp = (stack_bottom + stack_len) & !0xF;
        sp -= 8;
        unsafe { ptr::write(sp as *mut usize, crate::thread_exit as *const () as usize) };
        sp -= 8;
        unsafe { ptr::write(sp as *mut usize, entry_point) };

        Self {
            id,
            context: ThreadContext {
                rsp: sp,
                rbp: 0,
                rbx: 0,
                rdi: 0,
                rsi: 0,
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

/// Слот-маркер «главной нити»: main() — тоже контекст исполнения, но он не
/// лежит в массиве `threads` (там только нейроны 0..3). `current_thread ==
/// MAIN_THREAD` означает, что сейчас выполняется главная нить.
pub const MAIN_THREAD: usize = 4;

/// Сохранённый контекст main(). Заполняется при первом же переключении
/// (switch_context пишет в старый контекст) и используется для возврата
/// в главную нить, когда готовых нейронов не осталось.
pub static mut MAIN_CTX: ThreadContext = ThreadContext {
    rsp: 0,
    rbp: 0,
    rbx: 0,
    rdi: 0,
    rsi: 0,
    r12: 0,
    r13: 0,
    r14: 0,
    r15: 0,
    rflags: 0,
};

impl LimbicScheduler {
    pub const fn new() -> Self {
        Self {
            threads: [const { None }; 4],
            // Стартер — главная нить: main() уже исполняется, когда планировщик
            // инициализируется. Если поставить сюда реальный слот нейрона, первый
            // switch сохранит контекст main в чужую нить, а MAIN_CTX останется
            // нулевым — возврат в главную нить улетит на RSP=0 (Triple Fault).
            current_thread: MAIN_THREAD,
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

    /// Переключение контекста — один такт планировщика «Лимбик».
    ///
    /// Сохраняет текущее состояние процессора в контекст исполняемой нити
    /// (или в [`MAIN_CTX`], если выполняется main), выбирает следующую нить
    /// по приоритету и переключается на неё. Если готовых нейронов не
    /// осталось, управление возвращается в главную нить.
    ///
    /// Сама берёт лок `SCHEDULER`, но **отпускает его до `switch_context`**:
    /// задача нейрона, которой нужен планировщик (`wake_up`/`sleep`), не
    /// должна заблокироваться на локе, который держит переключатель.
    /// Адреса контекстов валидны всё время жизни программы — планировщик
    /// живёт в статическом `SCHEDULER` и не двигается.
    pub unsafe fn schedule() {
        let mut old_ptr: *mut ThreadContext = core::ptr::null_mut();
        let mut next_ctx: Option<ThreadContext> = None;

        {
            let mut guard = crate::SCHEDULER.lock();
            let sched = guard.as_mut().expect("scheduler not initialized");
            sched.global_ticks += 1;

            // Куда сохранять текущий контекст: MAIN_CTX для main, своя
            // структура — для нити. Сырой указатель обрывает borrow ещё до
            // обращения к другим слотам ниже.
            old_ptr = if sched.current_thread == MAIN_THREAD {
                core::ptr::addr_of_mut!(MAIN_CTX)
            } else {
                let slot = sched
                    .threads[sched.current_thread]
                    .as_mut()
                    .expect("current_thread points at an empty slot");
                core::ptr::addr_of_mut!(slot.context)
            };

            // Текущая нить уступает процессор: Ready + heartbeat + затухание
            // повышенного приоритета. main уступать нечего — его контекст
            // уже сохранён switch_context в MAIN_CTX.
            if sched.current_thread != MAIN_THREAD {
                if let Some(current) = sched.threads[sched.current_thread].as_mut() {
                    current.state = ThreadState::Ready;
                    current.last_pulse = sched.global_ticks;

                    if current.priority > current.base_priority {
                        current.priority -= 1;
                    }
                }
            }

            if let Some(next_id) = sched.pick_next_thread() {
                sched.current_thread = next_id;
                if let Some(next_thread) = sched.threads[next_id].as_mut() {
                    next_thread.state = ThreadState::Running;
                }
                next_ctx = Some(sched.threads[next_id].as_ref().unwrap().context);
            } else if sched.current_thread != MAIN_THREAD {
                // Готовых нейронов нет — возвращаемся в главную нить.
                sched.current_thread = MAIN_THREAD;
                next_ctx = Some(MAIN_CTX);
            }
        }

        if let Some(next) = next_ctx {
            if !old_ptr.is_null() {
                crate::switch_context(old_ptr, &next);
            }
        }
    }
}
