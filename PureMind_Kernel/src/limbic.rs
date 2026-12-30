//! Лимбическая система — глобальные модуляторы мозга (Этап IX, WP-32).
//!
//! В отличие от синапсов, которые меняют отдельные пути, лимбическая
//! система вещает всему мозгу сразу два сигнала:
//!
//! * **дофамин** — «это было хорошо / плохо». Он не знает, какой нейрон
//!   виноват в исходе; усилению подвергаются все синапсы со свежим следом
//!   активности (`ipc::SynapseWeight::tick`) — то есть путь, который только
//!   что привёл к результату. Так награда учит *путь*, а не один счётчик.
//! * **норадреналин (страх)** — «угроза». Сбой нейрона (исключение, рефлекс
//!   Ствола) на время [`FEAR_TICKS`] вдвое опускает пороги: мозг становится
//!   бдительнее — Кору будит и слабый сигнал, а обучение идёт вдвое быстрее
//!   (эмоциональная память: угрозу запоминают с одного раза).
//!
//! **Гипоталамус — гомеостаз:** давление сна растёт со временем бодрствования
//! (1 единица за [`PRESSURE_EVERY`] тиков, до +[`PRESSURE_MAX`]) и повышает
//! пороги: уставший мозг меньше реагирует на слабые стимулы. Сон
//! (`limbic::slept`) сбрасывает его. Энергетический бюджет Коры Ring 3
//! (энергия нейрона в `scheduler.rs`) — тоже часть лимбической оценки:
//! «есть ли на это энергия» — там, где решается, пропускать ли системный вызов.

use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};

/// Уровень дофамина: > 0 — награда, < 0 — неудача; затухает на 1 за тик.
static DOPAMINE: AtomicI32 = AtomicI32::new(0);
/// До какого тика действует норадреналин.
static FEAR_UNTIL: AtomicU64 = AtomicU64::new(0);

/// Выброс дофамина при успехе и при неудаче.
pub const DA_REWARD: i32 = 4;
pub const DA_FAILURE: i32 = -2;
/// Сколько тиков длится реакция на угрозу.
pub const FEAR_TICKS: u64 = 2048;

/// Исход действия: `k > 0` — успех (награда), `k < 0` — неудача.
pub fn reward(k: i32) {
    let target = if k > 0 { DA_REWARD } else { DA_FAILURE };
    DOPAMINE.store(target, Ordering::Relaxed);
    crate::neurolog::emit(|l| {
        l.push("limbic: dopamine ").push(if k > 0 { "+" } else { "" }).num(target as i64 as u64);
        l.push(if k > 0 { " (reward)" } else { " (failure)" });
    });
}

/// Угроза: сбой в мозге — включить бдительность.
pub fn fear(now: u64) {
    FEAR_UNTIL.store(now.saturating_add(FEAR_TICKS), Ordering::Relaxed);
}

pub fn afraid(now: u64) -> bool {
    now < FEAR_UNTIL.load(Ordering::Relaxed)
}

/// Тик последнего сна.
static LAST_SLEEP: AtomicU64 = AtomicU64::new(0);
/// Насколько растёт давление сна и за какой срок (медленно: минуты).
pub const PRESSURE_EVERY: u64 = 4096;
pub const PRESSURE_MAX: u32 = 400;

/// Давление сна: 0 сразу после сна, растёт до PRESSURE_MAX.
pub fn sleep_pressure(now: u64) -> u32 {
    let awake = now.saturating_sub(LAST_SLEEP.load(Ordering::Relaxed)) / PRESSURE_EVERY;
    (awake as u32).min(PRESSURE_MAX)
}

/// Мозг спал: давление сна сброшено.
pub fn slept(now: u64) -> u32 {
    let had = sleep_pressure(now);
    LAST_SLEEP.store(now, Ordering::Relaxed);
    had
}

/// Действующий порог нейрона: давление сна повышает его (усталость),
/// страх — вдвое опускает (бдительность).
pub fn threshold_now(base: u32, now: u64) -> u32 {
    let tired = base.saturating_add(sleep_pressure(now));
    if afraid(now) { (tired / 2).max(1) } else { tired }
}

/// Текущий дофамин; при страхе сигнал усиливается вдвое (эмоциональная память).
pub fn dopamine(now: u64) -> i32 {
    let da = DOPAMINE.load(Ordering::Relaxed);
    if afraid(now) { da.saturating_mul(2) } else { da }
}

/// Конец тика: модуляторы затухают.
pub fn tick() {
    let _ = DOPAMINE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |d| Some(d - d.signum()));
}
