//! Синаптический IPC (Inter-Process Communication)
//! Модуль обеспечивает передачу сообщений между функциональными блоками ядра.

/// Уникальный идентификатор нейрона (модуля)
pub type NeuronId = u32;

/// Ёмкость системы: максимальное число нейронов (почтовых ящиков и слотов
/// планировщика). Слоты 0..3 заняты ядром контура — 0=Ствол, 1=Таламус,
/// 2=Кора, 3=сенсор(COM1); 4..7 — под будущие органы чувств (клавиатура PS/2,
/// диск и т.д.). Определено здесь, потому что `NeuronId` живёт здесь, а
/// планировчик тянет константу отсюда (без цикла зависимостей).
pub const MAX_NEURONS: usize = 8;

/// Типы сигналов в системе
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalType {
    Data = 0,            // Передача обычных данных
    Interrupt = 1,      // Срочное прерывание/событие
    SystemRequest = 2,  // Запрос к системным службам
    Homeostasis = 3,     // Сигналы состояния здоровья системы
    LifePulse = 4,       // Импульс от Ствола (Heartbeat)
    ThalamicGate = 5,    // Сигнал-разрешение от Таламуса
    Emergency = 6,      // КРИТИЧЕСКИЙ СИГНАЛ ВЫЖИВАНИЯ
    SensoryGate = 7,     // Сенсорный сигнал, прошедший фильтр Таламуса (WP-5)
    CortexRequest = 8,   // Запрос от host-Коры по сети (WP-12)
    CortexSignal = 9,    // Ответ ядра host-Коре (WP-12, фаза Б — TX)
    TaskResult = 10,     // Результат задачи от Коры: payload[0]=task_id, [1]=успех (WP-13)
}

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

/// Синаптический вес связи между двумя нейронами
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SynapseWeight {
    pub source_id: NeuronId,
    pub target_id: NeuronId,
    pub weight: u32,
    pub activation_count: u32,
}

impl SynapseWeight {
    pub const fn new(source: NeuronId, target: NeuronId) -> Self {
        Self {
            source_id: source,
            target_id: target,
            weight: 1, // Начальный вес
            activation_count: 0,
        }
    }

    pub fn strengthen(&mut self) {
        self.activation_count += 1;
        // Вес растет логарифмически или линейно в зависимости от активаций
        self.weight += 1;
    }

    /// Направленная корректировка веса (WP-13): `delta > 0` — укрепление,
    /// `delta < 0` — ослабление. Вес не опускается ниже 1: связь не рвётся,
    /// просто становится минимальной (иначе провал задачи «убивал» бы путь).
    pub fn adjust(&mut self, delta: i32) {
        if delta >= 0 {
            self.weight = self.weight.saturating_add(delta as u32);
        } else {
            let magnitude = delta.unsigned_abs();
            self.weight = self.weight.saturating_sub(magnitude).max(1);
        }
    }
}

/// Кольцевой буфер для почтового ящика нейрона
pub struct Mailbox {
    buffer: [SynapseMessage; 16],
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
            }; 16],
            head: 0,
            tail: 0,
            count: 0,
        }
    }

    /// Попытка добавить сообщение в ящик
    pub fn push(&mut self, msg: SynapseMessage) -> Result<(), &'static str> {
        if self.count == 16 {
            return Err("Mailbox Full");
        }
        self.buffer[self.tail] = msg;
        self.tail = (self.tail + 1) % 16;
        self.count += 1;
        Ok(())
    }

    /// Попытка извлечь сообщение из ящика
    pub fn pop(&mut self) -> Option<SynapseMessage> {
        if self.count == 0 {
            return None;
        }
        let msg = self.buffer[self.head];
        self.head = (self.head + 1) % 16;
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
