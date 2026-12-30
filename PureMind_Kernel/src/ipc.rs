//! Синаптический IPC (Inter-Process Communication)
//! Модуль обеспечивает передачу сообщений между функциональными блоками ядра.

/// Уникальный идентификатор нейрона (модуля)
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub type NeuronId = u32;

/// Ёмкость системы: максимальное число нейронов (почтовых ящиков и слотов
/// планировщика). Слоты 0..3 заняты ядром контура — 0=Ствол, 1=Таламус,
/// 2=Кора, 3=сенсор(COM1); 4..7 — под будущие органы чувств (клавиатура PS/2,
/// диск и т.д.). Определено здесь, потому что `NeuronId` живёт здесь, а
/// планировчик тянет константу отсюда (без цикла зависимостей).
pub const MAX_NEURONS: usize = 16;

/// Типы сигналов в системе
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalType {
    Data = 0,            // Передача обычных данных
    Interrupt = 1,      // Срочное прерывание/событие
    SystemRequest = 2,  // Запрос к системным службам; для Ring 3 — «нейронный системный вызов» Стволу (syscall::Request)
    Homeostasis = 3,     // Сигналы состояния здоровья системы
    LifePulse = 4,       // Импульс от Ствола (Heartbeat)
    ThalamicGate = 5,    // Сигнал-разрешение от Таламуса
    Emergency = 6,      // КРИТИЧЕСКИЙ СИГНАЛ ВЫЖИВАНИЯ
    SensoryGate = 7,     // Сенсорный сигнал, прошедший фильтр Таламуса (WP-5)
    CortexRequest = 8,   // Запрос от host-Коры по сети (WP-12)
    CortexSignal = 9,    // Ответ ядра host-Коре (WP-12, фаза Б — TX)
    TaskResult = 10,     // Результат задачи от Коры: payload[0]=task_id, [1]=успех (WP-13)
    /// Ответ Ствола Ring 3: payload — [`crate::syscall::Reply`].
    StemReply = 12,
}

/// Идентификаторы синаптических путей вместо магических индексов массива.
///
/// Каждый путь — ребро «источник → приёмник»; вес пути укрепляется, когда
/// сигнал по нему проходит. `SYNAPSES[Path::X as usize]` — единственный
/// способ обращаться к весам: числовой индекс не скажет читателю, что это
/// за связь, и при вставке нового пути молча съезжает.
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    StemToThalamus = 0,
    ThalamusToCortex = 1,
    Com1ToThalamus = 2,
    ThalamusToCortexCom1 = 3,
    KbdToThalamus = 4,
    ThalamusToCortexKbd = 5,
    DiskToThalamus = 6,
    ThalamusToCortexDisk = 7,
    NetToThalamus = 8,
    ThalamusToCortexNet = 9,
    HostCortexToThalamus = 10,
    ThalamusToCortexHost = 11,
    /// Кора ядра передала сигнал Коре Ring 3.
    CortexToUserCortex = 12,
    /// Кора Ring 3 запросила действие у Ствола.
    UserCortexToStem = 13,
    /// Ствол ответил Коре Ring 3.
    StemToUserCortex = 14,
}

pub const PATH_COUNT: usize = 15;

/// Нейрон Коры Ring 3 (последний слот планировщика).
pub const USER_CORTEX_NEURON_ID: NeuronId = 7;
/// Сколько программ Ring 3 ядро запускает (нейроны 7..7+USER_PROGRAM_COUNT).
pub const USER_PROGRAM_COUNT: usize = 2;

/// Структура сообщения (Синапс)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SynapseMessage {
    pub source_id: NeuronId,
    pub target_id: NeuronId,
    pub signal_type: SignalType,
    pub priority: u32,
    pub payload: [u8; 32],
}

impl SynapseMessage {
    pub const fn new(source: NeuronId, target: NeuronId, s_type: SignalType, priority: u32, data: [u8; 32]) -> Self {
        Self {
            source_id: source,
            target_id: target,
            signal_type: s_type,
            priority,
            payload: data,
        }
    }
}

/// Синапс — связь «аксон источника → дендрит приёмника» (Этап IX, WP-31).
///
/// У синапса три величины, и каждая что-то решает:
///
/// * **эффективность** `weight` (100..=1000): насколько сильно импульс,
/// прошедший по этой связи, возбуждает приёмник. Слабый синапс сам по себе
/// не доводит нейрон до порога — сигнал не будит Кору, пока не суммируется
/// с другими или путь не укрепится. Так внимание становится свойством
/// сети, а не условием `if` в маршрутизаторе.
/// * **след активности** `trace` (512 тиков): «этот синапс работал недавно».
/// Когда приходит награда (дофамин, `limbic.rs`), усиливаются все синапсы
/// со свежим следом — то есть весь путь, который привёл к результату, а не
/// один заранее выбранный счётчик.
/// * **счётчик проходов** — для диагностики и затухания при сне.
///
/// Правила пластичности (только для `plastic` связей) — Этап X, WP-34:
/// **STDP** — пластичность, зависящая от *времени* между импульсом и спайком:
/// * LTP: импульс прошёл, приёмник сработал — связь усиливается на
///   `A_LTP · след_пре / 512` (чем свежее импульс, тем сильнее урок);
/// * LTD: приёмник сработал, *потом* пришёл импульс — связь ослабляется на
///   `A_LTD · след_поста / 256` (импульс «опоздал», причинности нет);
/// * дофамин поверх STDP: награда/неудача меняют эффективность путей со
///   свежим следом (`2·da` за тик) — reward-modulated STDP;
/// * забывание: путь без следов медленно возвращается к точке покоя
///   (1 за 1024 тика), при сне неиспользованный слабеет сразу на 25.
/// Причинность здесь — реальный механизм отбора: крепнут только пути,
/// чьи импульсы *предсказали* спайк приёмника.
/// Врождённые дуги (ствол↔таламус↔кора, ствол↔Кора Ring 3, COM1) начинаются
/// с эффективности 1000: они обязаны работать с первого такта. «Наивные»
/// пути остальных органов начинаются с 400: орган слышит, но Кору будит
/// лишь повторением или после обучения.
#[derive(Debug)]
pub struct SynapseWeight {
    pub source_id: NeuronId,
    pub target_id: NeuronId,
    plastic: bool,
    /// «Точка покоя» эффективности: врождённая дуга — 1000, наивный путь — 400.
    /// Неиспользуемый путь забывается не до нуля, а до своей точки покоя.
    baseline: u32,
    weight: AtomicU32,
    activation_count: AtomicU32,
    /// След пресинаптической активности: импульс прошёл по пути (Этап X).
    trace: AtomicU32,
    /// След постсинаптической активности: приёмник сработал недавно.
    /// Пара следов — то, из чего STDP вычисляет знак и величину изменения:
    /// импульс **до** спайка усиливает связь, спайк **до** импульса — ослабляет.
    post_trace: AtomicU32,
}

/// Диапазон эффективности: связь слабеет, но не рвётся.
pub const W_MAX: u32 = 1000;
pub const W_MIN: u32 = 100;
/// Эффективность врождённой дуги и «наивного» синапса.
pub const W_INNATE: u32 = 1000;
pub const W_NAIVE: u32 = 400;
/// Возбуждение, которое вносит в Кору фоновый гейт от Таламуса (бодрствование):
/// сам по себе он кору не будит — три таких гейта складываются в один спайк.
pub const W_AROUSAL: u32 = 200;
/// Окно пресинаптического следа в тиках таймера (τ+ для LTP).
pub const TRACE_MAX: u32 = 512;
/// Окно постсинаптического следа (τ− для LTD) — короче пресинаптического.
pub const POST_TRACE_MAX: u32 = 256;
/// Амплитуда STDP: усиление (импульс → спайк) и ослабление (спайк → импульс).
/// Асимметрия в пользу LTP — связь охотнее крепнет от причинного сигнала.
pub const A_LTP: i32 = 50;
pub const A_LTD: i32 = 40;
pub const W_DECAY: u32 = 25;
const DA_GAIN: i32 = 2;

impl SynapseWeight {
    pub const fn new(source_id: NeuronId, target_id: NeuronId, weight: u32, plastic: bool) -> Self {
        Self {
            source_id,
            target_id,
            plastic,
            baseline: weight,
            weight: AtomicU32::new(weight),
            activation_count: AtomicU32::new(0),
            trace: AtomicU32::new(0),
            post_trace: AtomicU32::new(0),
        }
    }
    /// Начальная эффективность и пластичность пути.
    pub const fn profile(path: Path) -> (u32, bool) {
        match path {
            // Фоновый гейт бодрствования — модуляторный вход, не ассоциативная связь.
            Path::ThalamusToCortex => (W_AROUSAL, false),
            Path::StemToThalamus
            | Path::Com1ToThalamus
            | Path::ThalamusToCortexCom1
            | Path::CortexToUserCortex
            | Path::UserCortexToStem
            | Path::StemToUserCortex => (W_INNATE, true),
            _ => (W_NAIVE, true),
        }
    }
    pub const fn new_at(path: Path) -> Self {
        let (source_id, target_id) = match path {
            Path::StemToThalamus => (0, 1),
            Path::ThalamusToCortex => (1, 2),
            Path::Com1ToThalamus => (3, 1),
            Path::ThalamusToCortexCom1 => (1, 2),
            Path::KbdToThalamus => (4, 1),
            Path::ThalamusToCortexKbd => (1, 2),
            Path::DiskToThalamus => (5, 1),
            Path::ThalamusToCortexDisk => (1, 2),
            Path::NetToThalamus => (6, 1),
            Path::ThalamusToCortexNet => (1, 2),
            Path::HostCortexToThalamus => (6, 1),
            Path::ThalamusToCortexHost => (1, 2),
            Path::CortexToUserCortex => (2, USER_CORTEX_NEURON_ID),
            Path::UserCortexToStem => (USER_CORTEX_NEURON_ID, 0),
            Path::StemToUserCortex => (0, USER_CORTEX_NEURON_ID),
        };
        let (weight, plastic) = Self::profile(path);
        Self::new(source_id, target_id, weight, plastic)
    }
    pub fn weight(&self) -> u32 { self.weight.load(Ordering::Relaxed) }
    pub fn activation_count(&self) -> u32 { self.activation_count.load(Ordering::Relaxed) }
    pub fn trace(&self) -> u32 { self.trace.load(Ordering::Relaxed) }
    pub fn post_trace(&self) -> u32 { self.post_trace.load(Ordering::Relaxed) }
    pub fn plastic(&self) -> bool { self.plastic }

    /// Пресинаптический спайк: импульс прошёл по синапсу. Ставит след
    /// активности; если приёмник сработал недавно (след поста свеж), импульс
    /// «опоздал» — по STDP связь ослабляется (LTD) пропорционально свежести.
    pub fn pre_spike(&self) {
        self.activation_count.fetch_add(1, Ordering::Relaxed);
        if !self.plastic {
            return;
        }
        let post = self.post_trace.load(Ordering::Relaxed);
        if post > 0 {
            self.add(-(A_LTD * post as i32 / POST_TRACE_MAX as i32));
        }
        self.trace.store(TRACE_MAX, Ordering::Relaxed);
    }

    /// Постсинаптический спайк: нейрон-приёмник сработал. Если по синапсу
    /// недавно проходил импульс (след прес свеж) — связь усиливается (LTP)
    /// пропорционально свежести: причинный сигнал учит связь. Ставит след
    /// поста: импульсы, пришедшие **после** спайка, будут ослаблены.
    pub fn post_spike(&self) {
        if !self.plastic {
            return;
        }
        let pre = self.trace.load(Ordering::Relaxed);
        if pre > 0 {
            self.add(A_LTP * pre as i32 / TRACE_MAX as i32);
        }
        self.post_trace.store(POST_TRACE_MAX, Ordering::Relaxed);
    }

    fn add(&self, delta: i32) {
        let _ = self.weight.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |w| {
            Some((w as i32 + delta).clamp(W_MIN as i32, W_MAX as i32) as u32)
        });
    }

    /// Усилить путь на `delta` (конкуренция), не выходя за максимум.
    pub fn bonus(&self, delta: u32) {
        self.add(delta as i32);
    }

    /// Ослабить путь на `W_DECAY` (конкуренция, сон), не рвя связь.
    pub fn decay(&self) {
        self.add(-(W_DECAY as i32));
    }

    /// Один тик жизни синапса: след стареет, дофамин (`da`) меняет
    /// эффективность путей со свежим следом, неиспользуемое забывается.
    pub fn tick(&self, da: i32, forget: bool) {
        if !self.plastic {
            return;
        }
        let post = self.post_trace.load(Ordering::Relaxed);
        if post > 0 {
            self.post_trace.fetch_sub(1, Ordering::Relaxed);
        }
        let trace = self.trace.load(Ordering::Relaxed);
        if trace == 0 {
            // Забывание — гомеостатическое: выученное изменение сверху
            // возвращается к точке покоя, врождённая дуга не слабеет.
            if forget && self.weight() > self.baseline {
                self.add(-1);
            }
            return;
        }
        self.trace.fetch_sub(1, Ordering::Relaxed);
        if da != 0 {
            // Дофамин поверх STDP: награда/неудача масштабируют недавний опыт
            // (reward-modulated STPD — модулятор не знает, какой путь виноват).
            self.add(da * DA_GAIN);
        }
    }

    /// Сон — консолидация: недавний опыт (свежий след) переходит в
    /// долговременную эффективность, кратковременная память очищается.
    pub fn consolidate(&self) -> bool {
        if !self.plastic {
            return false;
        }
        let fresh = self.trace.swap(0, Ordering::Relaxed) > 0;
        self.post_trace.store(0, Ordering::Relaxed);
        if fresh {
            self.add(50);
        }
        fresh
    }

    /// Прямая запись эффективности и счётчика (восстановление из памяти).
    pub fn restore(&self, weight: u32, activations: u32) {
        self.weight.store(weight.clamp(W_MIN, W_MAX), Ordering::Relaxed);
        self.activation_count.store(activations, Ordering::Relaxed);
        self.trace.store(0, Ordering::Relaxed);
        self.post_trace.store(0, Ordering::Relaxed);
    }
}

/// Сообщения, не дошедшие до адресата (ящик полон).
pub static DROPPED_TOTAL: AtomicU64 = AtomicU64::new(0);
pub static DROPPED_BY_TARGET: [AtomicU64; MAX_NEURONS] = [const { AtomicU64::new(0) }; MAX_NEURONS];

/// Провести импульс по синапсу `path` (Этап IX): путь отмечает проход
/// (след активности, Хебб), сообщение уходит в ящик приёмника, а приёмник
/// получает возбуждение, равное эффективности синапса. Будит ли импульс
/// нейрон — решает его потенциал и порог (`scheduler::excite`).
pub fn transmit(path: Path, msg: SynapseMessage) -> bool {
    let synapse = &SYNAPSES[path as usize];
    synapse.pre_spike();
    let w = synapse.weight();
    let delivered = send_counted(msg);
    if delivered {
        if let Some(s) = crate::SCHEDULER.lock().as_mut() {
            s.excite(msg.target_id, w, path);
        }
    }
    delivered
}

/// Таблица синапсов мозга: без мьютекса, все операции атомарны.
pub static SYNAPSES: [SynapseWeight; PATH_COUNT] = [
    SynapseWeight::new_at(Path::StemToThalamus),
    SynapseWeight::new_at(Path::ThalamusToCortex),
    SynapseWeight::new_at(Path::Com1ToThalamus),
    SynapseWeight::new_at(Path::ThalamusToCortexCom1),
    SynapseWeight::new_at(Path::KbdToThalamus),
    SynapseWeight::new_at(Path::ThalamusToCortexKbd),
    SynapseWeight::new_at(Path::DiskToThalamus),
    SynapseWeight::new_at(Path::ThalamusToCortexDisk),
    SynapseWeight::new_at(Path::NetToThalamus),
    SynapseWeight::new_at(Path::ThalamusToCortexNet),
    SynapseWeight::new_at(Path::HostCortexToThalamus),
    SynapseWeight::new_at(Path::ThalamusToCortexHost),
    SynapseWeight::new_at(Path::CortexToUserCortex),
    SynapseWeight::new_at(Path::UserCortexToStem),
    SynapseWeight::new_at(Path::StemToUserCortex),
];

/// Имя пути — для диагностики.
impl Path {
    pub const fn name(self) -> &'static str {
        match self {
            Path::StemToThalamus => "StemToThalamus",
            Path::ThalamusToCortex => "ThalamusToCortex",
            Path::Com1ToThalamus => "Com1ToThalamus",
            Path::ThalamusToCortexCom1 => "ThalamusToCortexCom1",
            Path::KbdToThalamus => "KbdToThalamus",
            Path::ThalamusToCortexKbd => "ThalamusToCortexKbd",
            Path::DiskToThalamus => "DiskToThalamus",
            Path::ThalamusToCortexDisk => "ThalamusToCortexDisk",
            Path::NetToThalamus => "NetToThalamus",
            Path::ThalamusToCortexNet => "ThalamusToCortexNet",
            Path::HostCortexToThalamus => "HostCortexToThalamus",
            Path::ThalamusToCortexHost => "ThalamusToCortexHost",
            Path::CortexToUserCortex => "CortexToUserCortex",
            Path::UserCortexToStem => "UserCortexToStem",
            Path::StemToUserCortex => "StemToUserCortex",
        }
    }
}

/// Каждые столько тиков неиспользуемый синапс слабеет на 1 (забывание)
/// и приводится в норму суммарная чувствительность Коры.
pub const FORGET_EVERY: u64 = 1024;
/// Суммарная эффективность «наивных» сенсорных входов Коры не превышает
/// этой величины: внимание «с нулевой суммой» — вырос один путь, остальные
/// пропорционально сжались (гомеостатическое масштабирование). Врождённая
/// дуга COM1 в нормировке не участвует: она обязана оставаться сильной.
pub const CORTEX_INPUT_CAP: u32 = 1200;
const CORTEX_GATES: [Path; 3] = [
    Path::ThalamusToCortexKbd,
    Path::ThalamusToCortexDisk,
    Path::ThalamusToCortexNet,
];

/// Гомеостаз Коры: если сумма эффективностей её наивных сенсорных входов
/// выше нормы, каждый сжимается пропорционально своей доле.
pub fn homeostasis() {
    let sum: u32 = CORTEX_GATES.iter().map(|p| SYNAPSES[*p as usize].weight()).sum();
    if sum <= CORTEX_INPUT_CAP {
        return;
    }
    for p in CORTEX_GATES {
        let s = &SYNAPSES[p as usize];
        let share = (s.weight() * (sum - CORTEX_INPUT_CAP)) / sum;
        let _ = s.weight.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |w| {
            Some((w.saturating_sub(share)).max(W_MIN))
        });
    }
}

/// Один тик жизни всех синапсов: следы стареют, дофамин учит недавние пути,
/// неиспользуемое забывается; затем модуляторы затухают.
pub fn synapse_tick(now: u64) {
    let da = crate::limbic::dopamine(now);
    let forget = now % FORGET_EVERY == 0;
    // Первый тик после выброса: сообщаем, скольким путям достался кредит.
    let first = matches!(da.abs(), 4 | 8); // первый тик выброса (при страхе сигнал удвоен)
    let mut credited = 0u64;
    for s in SYNAPSES.iter() {
        if first && s.plastic() && s.trace() > 0 {
            credited += 1;
        }
        s.tick(da, forget);
    }
    if first {
        crate::neurolog::emit(|l| {
            l.push("limbic: ").num(credited).push(" recent paths credited (dopamine ").num(da as i64 as u64).push(")");
        });
    }
    if forget {
        homeostasis();
    }
    crate::limbic::tick();
}

/// Отправить сообщение через глобальный диспетчер и сосчитать потерю.
pub fn send_counted(msg: SynapseMessage) -> bool {
    let target = msg.target_id as usize;
    let delivered = crate::DISPATCHER.lock().as_mut().map(|d| d.send(msg)).is_some_and(|r| r.is_ok());
    if !delivered {
        DROPPED_TOTAL.fetch_add(1, Ordering::Relaxed);
        if let Some(c) = DROPPED_BY_TARGET.get(target) {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }
    delivered
}

/// Ёмкость ящика нейрона: 64 сообщения (16 переполнялись потоком диска).
pub const MAILBOX_CAP: usize = 64;

pub struct Mailbox {
    buffer: [SynapseMessage; MAILBOX_CAP],
    head: usize,
    tail: usize,
    count: usize,
}

impl Mailbox {
    pub const fn new() -> Self {
        // Инициализация массива пустыми сообщениями
        // В no_std без Default используем ручное заполнение
        Self {
            buffer: [SynapseMessage {
                source_id: 0,
                target_id: 0,
                signal_type: SignalType::Data,
                priority: 0,
                payload: [0; 32],
            }; MAILBOX_CAP],
            head: 0,
            tail: 0,
            count: 0,
        }
    }

    /// Попытка добавить сообщение в ящик
    pub fn push(&mut self, msg: SynapseMessage) -> Result<(), &'static str> {
        if self.count == MAILBOX_CAP {
            return Err("Mailbox Full");
        }
        self.buffer[self.tail] = msg;
        self.tail = (self.tail + 1) % MAILBOX_CAP;
        self.count += 1;
        Ok(())
    }

    /// Попытка извлечь сообщение из ящика
    pub fn pop(&mut self) -> Option<SynapseMessage> {
        if self.count == 0 {
            return None;
        }
        let msg = self.buffer[self.head];
        self.head = (self.head + 1) % MAILBOX_CAP;
        self.count -= 1;
        Some(msg)
    }
}

/// Центральный диспетчер сообщений
pub struct SynapseDispatcher {
    // В будущем здесь будет динамический массив ящиков,
    // сейчас для теста создадим фиксированное количество
    pub mailboxes: [Mailbox; MAX_NEURONS],
}

impl SynapseDispatcher {
    pub const fn new() -> Self {
        Self {
            mailboxes: [const { Mailbox::new() }; MAX_NEURONS],
        }
    }

    /// Отправка сообщения через диспетчер
    pub fn send(&mut self, msg: SynapseMessage) -> Result<(), &'static str> {
        if msg.target_id as usize >= MAX_NEURONS {
            return Err("Target NeuronId out of range");
        }
        self.mailboxes[msg.target_id as usize].push(msg)
    }

    /// Получение сообщения для конкретного нейрона
    pub fn receive(&mut self, neuron_id: NeuronId) -> Option<SynapseMessage> {
        if neuron_id as usize >= MAX_NEURONS {
            return None;
        }
        self.mailboxes[neuron_id as usize].pop()
    }
}
