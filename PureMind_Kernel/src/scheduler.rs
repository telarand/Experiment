//! Планировщик «Лимбик» (Limbic Scheduler)
//! Модуль отвечает за управление потоками исполнения и распределение процессорного времени
//! на основе «веса» (приоритета) каждого нейрона.

use core::ptr;
use core::sync::atomic::Ordering;

use crate::ipc::{MAX_NEURONS, NeuronId};

/// Состояние потока исполнения
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    Ready,      // Готов к выполнению
    Running,    // Выполняется в данный момент
    Sleeping,   // Ожидает сообщения или события
    Terminated, // Завершен
}

/// Контекст нити для вытесняющего переключения (WP-3, шаг 3).
///
/// При переключении через ASM-трамплин полное состояние нити (15 GP-регистров
/// + кадр `iretq`) сохраняется **на её собственном стеке**. От структуры
/// требуется только один указатель — на младший слот этого блока:
///
/// ```text
///   [rsp + 0]   r15          ← context.rsp указывает сюда
///   [rsp + 8]   r14
///   …
///   [rsp + 112] rax
///   [rsp + 120] RIP   } кадр iretq (кладётся процессором при прерывании
///   [rsp + 128] CS    } или строится вручную для свежей нити)
///   [rsp + 136] RFLAGS
///   [rsp + 144] RSP
///   [rsp + 152] SS
/// ```
///
/// Унификация: кадр свежей нити (`build_start_frame`) и кадр, оставшийся
/// после вытеснения, имеют **одинаковый формат**, поэтому кооперативная
/// уступка (`int 0x40`) и вытеснение по таймеру идут через один трамплин.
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
    pub last_pulse: u64,    // Последний зарегистрированный импульс жизни
    pub entry_point: usize,  // Точка входа для рестарта
}

impl Thread {
    pub fn new(id: NeuronId, stack: &'static mut [u8], base_priority: u32, entry_point: usize) -> Self {
        let context_rsp = build_start_frame(stack, entry_point);

        Self {
            id,
            context: ThreadContext { rsp: context_rsp },
            state: ThreadState::Ready,
            priority: base_priority,
            base_priority,
            stack,
            last_pulse: 0,
            entry_point,
        }
    }
}

/// Построить стартовый кадр нити на её стеке.
///
/// Трамплин восстанавливает нить как 15 `pop` + `iretq`, поэтому на стеке
/// должен лежать именно такой кадр (младший адрес — первый `pop`):
///
/// ```text
///   [низкие адреса]
///     15 нулевых слотов регистров (r15 … rax)
///     RIP = entry_point
///     CS  = KERNEL_CS (сегмент OVMF, захватывается при init)
///     RFLAGS = 0x202 (бит 1 всегда 1, IF=1 — нить стартует с прерываниями)
///     RSP = top-8      (под этим адресом лежит трамплин завершения)
///     SS  = KERNEL_SS
///   [top-8]  thread_exit — «адрес возврата» точки входа
/// ```
///
/// Возвращает указатель на первый (младший) регистровый слот — это значение
/// попадает в [`ThreadContext::rsp`].
///
/// # Panics
/// Не паникует: все записи идут в пределы стека, выделенного аллокатором.
pub(crate) fn build_start_frame(stack: &mut [u8], entry_point: usize) -> usize {
    let bottom = stack.as_ptr() as usize;
    let len = stack.len();

    // Вершина стека, выровненная по 16 (требование ABI для точки входа).
    let mut sp = (bottom + len) & !0xF;

    // «Адрес возврата» точки входа: когда задача отработает и сделает свой
    // `ret`, управление уйдёт в трамплин завершения, а не в мусор стека.
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, crate::thread_exit as *const () as usize) };
    let entry_rsp = sp;

    // Кадр iretq, выкладываемый сверху вниз: SS, RSP, RFLAGS, CS, RIP.
    // Сегменты — те самые, что выставлены прошивкой OVMF (захватываются в
    // `interrupts::InterruptManager::init`); hardcoded 0x30/0x38 здесь
    // стали бы бомбой при любой другой прошивке.
    sp -= 8;
    unsafe {
        ptr::write(
            sp as *mut usize,
            crate::interrupts::KERNEL_SS.load(Ordering::Relaxed) as usize,
        )
    };
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, entry_rsp) };
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, 0x202) }; // RFLAGS: bit1=1, IF=1
    sp -= 8;
    unsafe {
        ptr::write(
            sp as *mut usize,
            crate::interrupts::KERNEL_CS.load(Ordering::Relaxed) as usize,
        )
    };
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, entry_point) };

    // 15 нулевых регистровых слотов: pop идёт от r15 (младший адрес) к rax.
    // Начальные значения регистров нити — нули.
    for _ in 0..15 {
        sp -= 8;
        unsafe { ptr::write(sp as *mut usize, 0) };
    }

    sp
}

/// Основной планировщик «Лимбик»
pub struct LimbicScheduler {
    pub threads: [Option<Thread>; MAX_NEURONS],
    pub current_thread: usize,
    pub global_ticks: u64,
}

/// Слот-маркер «главной нити»: main() — тоже контекст исполнения, но он не
/// лежит в массиве `threads` (там только нейроны 0..MAX_NEURONS-1).
/// `current_thread == MAIN_THREAD` означает, что сейчас выполняется главная
/// нить. Маркер обязан лежать **за пределами** массива нейронов — поэтому он
/// равен `MAX_NEURONS`, а не захардкоженной четвёрке.
pub const MAIN_THREAD: usize = MAX_NEURONS;

/// Сохранённый контекст main(). Заполняется при первом же переключении
/// (трамплин пишет указатель блока регистров) и используется для возврата
/// в главную нить, когда готовых нейронов не осталось.
pub static mut MAIN_CTX: ThreadContext = ThreadContext { rsp: 0 };

impl LimbicScheduler {
    pub const fn new() -> Self {
        Self {
            threads: [const { None }; MAX_NEURONS],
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
        if id as usize >= MAX_NEURONS {
            return Err("Too many neurons");
        }
        self.threads[id as usize] = Some(thread);
        Ok(())
    }

    pub fn wake_up(&mut self, id: NeuronId) {
        // Граница: нейронов с id >= MAX_NEURONS не существует. Раньше индекс
        // шёл без проверки — любой ошибочный NeuronId ронял ядро в panic, а
        // ядро не должно паниковать (дисциплина Redox). Источник новых
        // вызовов — будущие органы чувств, поэтому проверка на границе системы.
        if id as usize >= MAX_NEURONS {
            return;
        }
        if let Some(thread) = self.threads[id as usize].as_mut() {
            thread.state = ThreadState::Ready;

            // Нить могла завершиться через `thread_exit` — тогда её сохранённый
            // контекст указывает на спин-лук за `int 0x40`, и возобновление
            // оттуда уйдёт в вечный цикл. Перестраиваем стартовый кадр: нить
            // начнёт заново с точки входа. Безопасно: целевая нить не
            // выполняется (мы под локом SCHEDULER, а спящую нить никто не
            // крутит — `timer_preempt` не вытесняет Sleeping).
            thread.context.rsp = build_start_frame(thread.stack, thread.entry_point);
        }
    }

    pub fn sleep(&mut self, id: NeuronId) {
        if id as usize >= MAX_NEURONS {
            return;
        }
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

    /// Уступить процессор — кооперативный путь, унифицированный с вытеснением
    /// (WP-3, шаг 3).
    ///
    /// Программное прерывание `int 0x40` идёт в тот же трамплин, что и тик
    /// таймера: трамплин сохраняет полный контекст на стеке текущей нити и
    /// вызывает [`timer_preempt`], которая выбирает следующую нить. Когда
    /// готовых нейронов не остаётся, управление возвращается в главную нить —
    /// то есть `schedule()` возвращается как полноценная функция.
    ///
    /// # Safety
    ///
    /// Требует загруженной IDT с вектором 0x40 (см. `interrupts`).
    pub unsafe fn schedule() {
        core::arch::asm!("int 0x40");
    }
}

/// Обработчик переключения контекста — вызывается ASM-трамплином (таймер или
/// `int 0x40`) при выключенных прерываниях.
///
/// Сохраняет точку возобновления текущей нити (указатель блока регистров на
/// её стеке), выбирает следующую нить по приоритету и возвращает указатель
/// на её блок регистров. Трамплин делает `mov rsp, rax` и восстанавливает
/// нить.
///
/// Если лок `SCHEDULER` занят (`try_lock`), переключения не происходит:
/// вытеснять нить внутри критической секции (`stem::pulse`, `wake_up`,
/// `sleep`) нельзя — попытка повторится на следующем тике. Это же спасает от
/// дедлока: заблокированный лок не ждём, а уходим.
///
/// # Safety
///
/// Вызывается только из трамплина; прерывания в этот момент выключены.
pub extern "C" fn timer_preempt(old_ptr: *mut usize) -> *mut usize {
    let mut guard = match crate::SCHEDULER.try_lock() {
        Some(g) => g,
        None => return old_ptr,
    };
    let sched = match guard.as_mut() {
        Some(s) => s,
        None => return old_ptr,
    };

    sched.global_ticks += 1;

    // Точка возобновления текущей нити — блок сохранённых регистров на её
    // стеке. Для main это MAIN_CTX, для нейрона — его собственный контекст.
    if sched.current_thread == MAIN_THREAD {
        // SAFETY: единственный писатель — трамплин под локом SCHEDULER.
        unsafe { MAIN_CTX.rsp = old_ptr as usize };
    } else if let Some(current) = sched.threads[sched.current_thread].as_mut() {
        current.context.rsp = old_ptr as usize;

        // Нить, вытесненную посреди выполнения, возвращаем в очередь. Sleeping
        // не трогаем: нить сама ушла в сон (thread_exit / sleep). Безусловный
        // `Ready` здесь означал, что завершившаяся нить с наивысшим приоритетом
        // выбиралась обратно и iretq возвращал её в вечный спин-лук после
        // `int 0x40` — main при этом голодал (диагностировано в QEMU).
        if current.state == ThreadState::Running {
            current.state = ThreadState::Ready;
        }
        current.last_pulse = sched.global_ticks;
        if current.priority > current.base_priority {
            current.priority -= 1;
        }
    }

    // Следующая нить по приоритету. Если готовых нейронов нет — возвращаемся
    // в главную нить (MAIN_CTX); если мы и так в main — остаёмся на месте.
    let next_ptr: usize = match sched.pick_next_thread() {
        Some(next_id) => {
            sched.current_thread = next_id;
            if let Some(next_thread) = sched.threads[next_id].as_mut() {
                next_thread.state = ThreadState::Running;
            }
            sched.threads[next_id].as_ref().unwrap().context.rsp
        }
        None => {
            if sched.current_thread == MAIN_THREAD {
                old_ptr as usize
            } else {
                sched.current_thread = MAIN_THREAD;
                // SAFETY: MAIN_CTX.rsp заполнен при первом уходе из main.
                unsafe { MAIN_CTX.rsp }
            }
        }
    };

    drop(guard);
    next_ptr as *mut usize
}
