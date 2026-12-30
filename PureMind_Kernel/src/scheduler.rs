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
    pub base_priority: u32, // Базовый «инстинкт» нейрона: задаёт его тонический уровень возбуждения (×40)
    /// Мембранный потенциал: сумма синаптических возбуждений минус утечка.
    /// Нейрон срабатывает (просыпается и исполняет один «всплеск»), когда
    /// потенциал достигает `threshold`; из готовых нейронов первым получает
    /// процессор самый возбуждённый (Этап IX, WP-30).
    pub potential: u32,
    /// Порог срабатывания. Ствол и Таламус — рефлекторные реле (1), Кора —
    /// 800: её будит лишь сильная (врождённая или выученная) связь либо
    /// сумма нескольких слабых.
    pub threshold: u32,
    /// Сколько раз нейрон сработал от возбуждения (спайков).
    pub fired: u64,
    /// Последняя запись «подпорогового» сигнала — чтобы не заливать консоль.
    last_subthreshold_log: u64,
    /// Сток контекста нити: для нейронов ядра — их рабочий стек, для
    /// user-потоков — **стек ядра** этого потока (см. `is_user`).
    pub stack: &'static mut [u8],
    pub last_pulse: u64,    // Последний зарегистрированный импульс жизни
    pub entry_point: usize,  // Точка входа для рестарта
    /// Ring 3: кадр iretq уходит в user-сегменты, а `stack` — стек ядра.
    pub is_user: bool,
    /// Пользовательский стек (RSP в кадре iretq user-потока).
    pub user_rsp: usize,
    /// Энергия user-потока — ресурс «лимбической» оценки запросов (см. syscall).
    pub energy: u32,
}

impl Thread {
    pub fn new(id: NeuronId, stack: &'static mut [u8], base_priority: u32, entry_point: usize) -> Self {
        let context_rsp = build_start_frame(stack, entry_point);

        Self {
            id,
            context: ThreadContext { rsp: context_rsp },
            state: ThreadState::Ready,
            base_priority,
            stack,
            last_pulse: 0,
            entry_point,
            is_user: false,
            user_rsp: 0,
            energy: 0,
            potential: Self::tonic_of(base_priority),
            threshold: Self::threshold_of(id),
            fired: 0,
            last_subthreshold_log: 0,
        }
    }

    /// Тонический (фоновый) уровень возбуждения нейрона — наследие прежних
    /// приоритетов: ствол всегда «громче» сенсоров, сенсоры — коры.
    pub const fn tonic_of(base_priority: u32) -> u32 {
        base_priority * TONIC_UNIT
    }

    /// Порог срабатывания нейрона по его роли в контуре.
    pub const fn threshold_of(id: NeuronId) -> u32 {
        match id {
            2 => CORTEX_THRESHOLD,                      // Кора ядра
            7..=15 => CORTEX_THRESHOLD,                 // Кора Ring 3
            _ => 1,                                    // Ствол, Таламус, органы чувств
        }
    }

    /// User-поток (Ring 3). `kernel_stack` — стек, на котором процессор
    /// работает в Ring 0 (TSS.RSP0) и на котором хранится его контекст;
    /// `entry_point` и `user_rsp` — код и стек в регионе пользователя.
    pub fn new_user(
        id: NeuronId,
        kernel_stack: &'static mut [u8],
        base_priority: u32,
        entry_point: usize,
        user_rsp: usize,
    ) -> Self {
        let context_rsp = build_user_start_frame(kernel_stack, entry_point, user_rsp);
        Self {
            id,
            context: ThreadContext { rsp: context_rsp },
            state: ThreadState::Ready,
            base_priority,
            stack: kernel_stack,
            last_pulse: 0,
            entry_point,
            is_user: true,
            user_rsp,
            energy: Self::MAX_ENERGY,
            potential: Self::tonic_of(base_priority),
            threshold: Self::threshold_of(id),
            fired: 0,
            last_subthreshold_log: 0,
        }
    }

    pub const MAX_ENERGY: u32 = 100;
}

impl Thread {
    /// Перестроить стартовый кадр нити (она в этот момент не выполняется).
    pub(crate) fn rebuild_start_frame(&mut self) {
        if self.is_user {
            self.context.rsp = build_user_start_frame(self.stack, self.entry_point, self.user_rsp);
        } else {
            self.context.rsp = build_start_frame(self.stack, self.entry_point);
        }
    }
}

/// Стартовый кадр user-потока на стеке ядра.
///
/// То же расположение, что у [`build_start_frame`], но кадр iretq ведёт
/// в Ring 3: CS/SS — user-селекторы (RPL 3), RSP — пользовательский стек.
/// Возврат по `ret` из точки входа user-кода не предусмотрен: программа
/// завершает работу только через syscall `SLEEP`.
pub(crate) fn build_user_start_frame(kernel_stack: &mut [u8], entry_point: usize, user_rsp: usize) -> usize {
    use core::sync::atomic::Ordering;
    let mut sp = (kernel_stack.as_ptr() as usize + kernel_stack.len()) & !0xF;
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, crate::gdt::USER_SS.load(Ordering::Relaxed) as usize) };
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, user_rsp) };
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, 0x202) };
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, crate::gdt::USER_CS.load(Ordering::Relaxed) as usize) };
    sp -= 8;
    unsafe { ptr::write(sp as *mut usize, entry_point) };
    for _ in 0..15 {
        sp -= 8;
        unsafe { ptr::write(sp as *mut usize, 0) };
    }
    sp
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

/// Единица тонического возбуждения на пункт прежнего базового приоритета.
pub const TONIC_UNIT: u32 = 40;
/// Потолок потенциала (4 × максимальная эффективность синапса).
pub const POTENTIAL_MAX: u32 = 4000;
/// Утечка: на сколько ослабевает потенциал за тик таймера. Окно временной
/// суммации для наивного синапса (400) — около 400 тиков.
pub const LEAK: u32 = 1;
/// Порог Коры: максимальная эффективность синапса 1000, наивный — 400.
pub const CORTEX_THRESHOLD: u32 = 800;
/// Не чаще чем раз в столько тиков писать о подпороговом импульсе.
const SUBTHRESHOLD_LOG_EVERY: u64 = 1024;

/// Основной планировщик — не очередь с приоритетами, а популяция нейронов
/// «интегрируй-и-срабатывай» (Этап IX, WP-30): каждый нейрон суммирует
/// возбуждение пришедших импульсов, теряет его утечкой и срабатывает при
/// достижении порога. Такт процессора получает самый возбуждённый из готовых.
pub struct LimbicScheduler {
    pub threads: [Option<Thread>; MAX_NEURONS],
    pub current_thread: usize,
    pub global_ticks: u64,
    /// Контекст текущей нити сохранять не нужно (см. `interrupts::emergency`):
    /// его кадр уже перестроен, а точка, где произошло исключение, мертва.
    pub abandon_current: bool,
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
            abandon_current: false,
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

    /// Разбудить нейрон: «для тебя есть сигнал».
    ///
    /// Спящий или завершившийся нейрон перезапускается с точки входа
    /// (его сохранённый кадр — точка сна, из которой нельзя продолжать).
    /// Нейрон, который уже готов или исполняется, **не** перезапускается:
    /// он найдёт новое сообщение в своём ящике в цикле приёма. Иначе любой
    /// ответ на запрос перезапускал бы нейрон посреди его работы.
    pub fn wake_up(&mut self, id: NeuronId) {
        if id as usize >= MAX_NEURONS {
            return;
        }
        if let Some(thread) = self.threads[id as usize].as_mut() {
            match thread.state {
                ThreadState::Ready | ThreadState::Running => {}
                ThreadState::Sleeping | ThreadState::Terminated => {
                    thread.state = ThreadState::Ready;
                    thread.rebuild_start_frame();
                    // Спайк израсходован на пробуждение: нейрон несёт в
                    // планировщик не больше одного сильного импульса, а не
                    // сумму всего, что накопилось за время отдыха.
                    thread.potential = thread.potential.min(crate::ipc::W_MAX);
                }
            }
        }
    }

    /// Нейрон отработал всплеск и уснул: спайк израсходован, мембрана
    /// возвращается к покою (потенциал 0). Подпороговые импульсы при этом
    /// суммировались *до* спайка — после него мозг начинает накапливать заново.
    pub fn sleep(&mut self, id: NeuronId) {
        if id as usize >= MAX_NEURONS {
            return;
        }
        if let Some(thread) = self.threads[id as usize].as_mut() {
            thread.state = ThreadState::Sleeping;
            thread.potential = 0;
        }
    }

    /// Синапс доставил нейрону возбуждение `w`. Спящий нейрон срабатывает
    /// (спайк: просыпается и исполняет всплеск с точки входа), только если
    /// потенциал достиг порога; иначе импульс остаётся подпороговым —
    /// сообщение лежит в ящике до следующего срабатывания, а его
    /// возбуждение суммируется со следующими.
    pub fn excite(&mut self, id: NeuronId, w: u32, via: crate::ipc::Path) {
        let now = self.global_ticks;
        let Some(thread) = self.threads.get_mut(id as usize).and_then(|t| t.as_mut()) else {
            return;
        };
        let was_resting = matches!(thread.state, ThreadState::Sleeping | ThreadState::Terminated);
        thread.potential = thread.potential.saturating_add(w).min(POTENTIAL_MAX);
        if !was_resting || via == crate::ipc::Path::ThalamusToCortex {
            return; // фоновый гейт бодрствования не логируем: он идёт каждый пульс
        }
        let theta = crate::limbic::threshold_now(thread.threshold, now);
        let potential = thread.potential;
        if potential >= theta {
            thread.fired += 1;
            let fired = thread.fired;
            drop(thread);
            // Постсинаптический спайк (Этап X, STDP): все синапсы, чьи импульсы
            // пришли к этому нейрону незадолго до срабатывания, усиливаются
            // (LTP); их след поста ставится — поздние импульсы ослабнут (LTD).
            for syn in crate::ipc::SYNAPSES.iter() {
                if syn.target_id == id {
                    syn.post_spike();
                }
            }
            self.wake_up(id);
            crate::neurolog::emit(|l| {
                l.push("neuron ").num(id as u64).push(": fired #").num(fired);
                l.push(" (p=").num(potential as u64).push(" >= ").num(theta as u64);
                l.push(", via ").push(via.name()).push(")");
            });
        } else if now.saturating_sub(thread.last_subthreshold_log) >= SUBTHRESHOLD_LOG_EVERY {
            thread.last_subthreshold_log = now;
            drop(thread);
            crate::neurolog::emit(|l| {
                l.push("neuron ").num(id as u64).push(": subthreshold (p=");
                l.num(potential as u64).push(" < ").num(theta as u64);
                l.push(", via ").push(via.name()).push(")");
            });
        }
    }

    /// Один тик таймера — «натуральный» ритм мозга: потенциалы текут по
    /// законам нейрона, синапсы стареют и учатся, модуляторы затухают.
    pub fn neural_tick(&mut self) {
        let now = self.global_ticks;
        for slot in self.threads.iter_mut() {
            if let Some(t) = slot.as_mut() {
                let tonic = Thread::tonic_of(t.base_priority);
                match t.state {
                    // Спящий нейрон теряет возбуждение: подпороговый импульс
                    // «забывается» примерно за 400 тиков.
                    ThreadState::Sleeping | ThreadState::Terminated => {
                        t.potential = t.potential.saturating_sub(LEAK);
                    }
                    // Готовый нейрон не может заморить себя: его возбуждение
                    // держится не ниже тонуса и подрастает — он дождётся такта.
                    ThreadState::Ready => {
                        t.potential = t.potential.saturating_sub(LEAK).max(tonic).saturating_add(1).min(POTENTIAL_MAX);
                    }
                    // Работающий — стремится к своему тонусу.
                    ThreadState::Running => {
                        if t.potential > tonic {
                            t.potential = t.potential.saturating_sub(LEAK);
                        } else if t.potential < tonic {
                            t.potential += 1;
                        }
                    }
                }
                if t.is_user && t.energy < Thread::MAX_ENERGY {
                    t.energy += 1;
                }
            }
        }
        crate::ipc::synapse_tick(now);
    }

    pub fn pick_next_thread(&mut self) -> Option<usize> {
        // Самый возбуждённый из готовых нейронов; при равенстве — младший id.
        let mut best_thread = None;
        let mut max_potential = 0;

        for (id, thread_opt) in self.threads.iter().enumerate() {
            if let Some(thread) = thread_opt {
                if thread.state == ThreadState::Ready || thread.state == ThreadState::Running {
                    if thread.potential > max_potential {
                        max_potential = thread.potential;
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
/// её стеке), выбирает следующую нить — самую возбуждённую — и возвращает указатель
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
    // Таймер защищён от вытеснения только лок SCHEDULER через `try_lock`:
    // занят — остаёмся на месте, попытка повторится на следующем тике.
    let mut guard = match crate::SCHEDULER.try_lock() {
        Some(g) => g,
        None => return old_ptr,
    };
    let sched = match guard.as_mut() {
        Some(s) => s,
        None => return old_ptr,
    };
    sched.global_ticks += 1;
    // Ритм мозга: потенциалы, синапсы, модуляторы — по одному шагу за тик.
    sched.neural_tick();
    let next = switch_from(sched, old_ptr as usize);
    drop(guard);
    next as *mut usize
}

/// Общая часть переключения: сохранить текущую нить (если её не бросили),
/// выбрать следующую и подготовить её стек ядра. Вызывается только под
/// локом `SCHEDULER` при выключенных прерываниях — и тиком таймера, и
/// syscall-шлюзом (`syscall::dispatch`).
///
/// Возвращает указатель блока регистров нити, в которую уходим.
pub(crate) fn switch_from(sched: &mut LimbicScheduler, old_ptr: usize) -> usize {

    if sched.abandon_current {
        // Аварийный выход (interrupts::emergency): контекст текущей нити
        // отбрасывается, она перезапускается с точки входа. Кадр пишется
        // на её стек здесь — обработчик исключения к этому моменту свой
        // стек уже не использует (для user-потока это верхушка того же стека).
        sched.abandon_current = false;
        if sched.current_thread != MAIN_THREAD {
            if let Some(current) = sched.threads[sched.current_thread].as_mut() {
                let ticks = sched.global_ticks;
                crate::stem::restart_neuron(current, ticks);
            }
        }
    } else if sched.current_thread == MAIN_THREAD {
        // SAFETY: единственный писатель — трамплин под локом SCHEDULER.
        unsafe { MAIN_CTX.rsp = old_ptr }
    } else if let Some(current) = sched.threads[sched.current_thread].as_mut() {
        current.context.rsp = old_ptr;

        // Нить, вытесненную посреди выполнения, возвращаем в очередь. Sleeping
        // не трогаем: нить сама ушла в сон (thread_exit / sleep / syscall).
        if current.state == ThreadState::Running {
            current.state = ThreadState::Ready;
        }
        current.last_pulse = sched.global_ticks;
    }

    let next_ptr: usize = match sched.pick_next_thread() {
        Some(next_id) => {
            sched.current_thread = next_id;
            if let Some(next_thread) = sched.threads[next_id].as_mut() {
                next_thread.state = ThreadState::Running;
                // Прерывание из Ring 3 придёт на TSS.RSP0 — это стек ядра
                // именно этого потока.
                if next_thread.is_user {
                    crate::gdt::set_rsp0(crate::gdt::kernel_stack_top(next_thread.stack));
                }
            }
            sched.threads[next_id].as_ref().unwrap().context.rsp
        }
        None => {
            if sched.current_thread == MAIN_THREAD {
                old_ptr
            } else {
                sched.current_thread = MAIN_THREAD;
                // SAFETY: MAIN_CTX.rsp заполнен при первом уходе из main.
                unsafe { MAIN_CTX.rsp }
            }
        }
    };
    next_ptr
}
