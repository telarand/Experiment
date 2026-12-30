# 📂 CONTEXT: Сводка состояния Pure Mind OS

> Этот файл — **точка входа** для погружения в проект. Всё, что здесь описано,
> **сверено с реальным кодом**, а не только с документацией.
> Дата сверки: **2026-11-04** (WP-18a — своя GDT с user-сегментами + TSS; блокер #5 снят в WP-17b).
>
> Если между этим файлом и проектными документами возникает расхождение —
> приоритет у **кода** и у этого файла.

---

## 1. Что такое Pure Mind OS

Экспериментальная ОС, ядро которой построено как **модульный электронный мозг**.
Вместо классической структуры ОС — функциональные отделы (Ствол, Таламус, Кора),
общение через «синапсы» (IPC) и распределение ресурсов по «весу значимости»
(Лимбический планировщик). Цель — **настоящий электронный мозг**, а не метафора.
Нейроны (потоки), синапсы (веса) и «обучение» (+2/−1) — **ранний задел** и
вынужденное упрощение, пока структура только строится, а не финальный вид «разума».

Концептуальная база: `Основа.md` (онтология «мозг → функция») и
`Интеграция_Ядра.md` (архитектура колец Ring 0-3) — в корне репозитория.

---

## 2. Технологический стек

| Компонент | Значение |
| :--- | :--- |
| Язык | Rust (Nightly) |
| Режим | `no_std`, bare-metal |
| Таргет | `x86_64-unknown-uefi` |
| Загрузка | UEFI → OVMF → QEMU |
| Зависимости | `x86_64 0.15.5`, `spin 0.9` (крейты `uefi`/`uefi-services` удалены в WP-17a) |
| Feature-флаг | `#![feature(abi_x86_interrupt)]` (в `main.rs`) |

**Чего в зависимостях нет и не нужно:** внешний аллокатор
(`linked_list_allocator`) — research spike WP-2 выбрал **собственный слот-пул**
на статической куче (`src/allocator.rs`): ноль новых зависимостей, сборка
остаётся оффлайн-предсказуемой, изоляция регионов встроена в аллокатор.
`spin` добавлен в WP-0.

---

## 3. Текущее состояние (кратко)

**Этап V «Разум» завершён.** Работает полный когнитивный цикл:

```
сенсор → Таламус → Кора → задача → обратная связь → укрепление синапсов
```

| WP | Что | Статус |
| :--- | :--- | :--- |
| WP-0 | `static mut` → `spin::Mutex` (SCHEDULER/DISPATCHER/SYNAPSES) | ✅ |
| WP-1 | Модуль «Ствол» (LifePulse + watchdog + рестарт) | ✅ |
| WP-2 | Аллокатор (слот-пул, 16×4096, изоляция регионов) | ✅ |
| WP-3 | Прерывания + вытесняющая многозадачность (LAPIC, `iretq`) | ✅ |
| WP-4 | Орган чувств: COM1 (UART 16550) | ✅ |
| WP-5 | Таламус-Диспетчер (маршрутизация сигналов) | ✅ |
| WP-6 | Планировщик 4→8 нейронов (`MAX_NEURONS`) | ✅ |
| WP-7 | Орган чувств: клавиатура PS/2 | ✅ |
| WP-8 | Орган чувств: диск ATA PIO (LBA28) | ✅ |
| WP-9 | Разделение сенсорных путей | ✅ |
| WP-10 | Орган чувств: сеть e1000 (RX, DMA) | ✅ |
| WP-11 | `emergency_handler` в IDT (#PF/#SS/#GP/#DF) | ✅ |
| WP-12 | Кора → host-процесс `cortex` (шлюз 0x88B5) | ✅ |
| WP-12b | **Обратный канал TX e1000 (ядро → Кора), `cortex --receive`** | ✅ |
| WP-13 | Цикл обучения (TaskResult +2/-1, пол веса 1) | ✅ |
| WP-14 | Система задач (`cortex --task/--tasks`, JSON) | ✅ |
| WP-15 | Финальная интеграция, стресс 4 задачи | ✅ |
| WP-16 | Кора в Ring 3 (пользовательское пространство) | 🔜 разблокирован → WP-18..20 |
| WP-17a | Отказ от крейтов `uefi`/`uefi-services`: свой `efi_main`, `panic_handler`, консоль на UART 0x3F8 | ✅ 9940e44 |
| WP-17b | Handoff: `GetMemoryMap` → identity-map → `ExitBootServices` → свой `CR3`; блокер #5 снят | ✅ 808fa9c |
| WP-18a | Своя GDT: kernel+user сегменты (DPL=3) + TSS (RSP0); ядро грузится на ней | ✅ |

**Этап VI «Самостоятельное ядро» начат.** Ядро работает на **своих таблицах
страниц** (identity-map VA==PA, страницы 2 MiB, MMIO uncacheable), Boot Services
выключены. **WP-18a:** своя GDT с kernel+user сегментами (DPL=3) и TSS (RSP0)
загружена — ядро грузится на ней без Triple Fault. Осталось: WP-18b (iretq в
Ring 3 и обратно), WP-19 (syscall/int-шлюз), WP-20 (ELF + `cortex` в Ring 3).

Актуальное состояние `src/`: **11 файлов** — `main.rs`, `ipc.rs`, `scheduler.rs`,
`stem.rs`, `interrupts.rs`, `allocator.rs`, `sensors.rs` (все органы чувств —
в `sensors.rs`), `console.rs` (UART 0x3F8), `efi.rs` (структуры UEFI +
`GetMemoryMap`/`ExitBootServices`), `paging.rs` (identity-map + `load_cr3` +
`map_mmio_2m`), `gdt.rs` (своя GDT: kernel+user сегменты + TSS).

Детали устройства кода — `CODE_INVENTORY.md`. История QEMU-прогонов по WP —
`VALIDATION.md`.

---

## 4. Блокеры и аварии (кратко)

| # | Проблема | Статус | Коротко |
| :--- | :--- | :--- | :--- |
| 5 | Paging `CR3` → Triple Fault | ✅ Решено (WP-17b) | Причина была не «VA≠PA», а свой CR3 при живых Boot Services. Лечение: `GetMemoryMap` → identity-map → `ExitBootServices` → `mov cr3` |
| 6 | `sti` → Triple Fault | ✅ | pending LAPIC-тик на not-present гейт; полная 256-векторная IDT |

Подробные инварианты (переключение контекста, ABI MSVC, блокировки при
вытеснении, контур сигнала) — `INVARIANTS.md`. Канон аварий —
`PureMind_Kernel/DEBT_AND_FAILURES.md`.

---

## 5. Среда, правила, инструменты

Windows + `.venv` + `.mcp` (qemu-mcp, qemu-gdb) + lifecycle-перерождение.
Ключевые ограничения: `run.bat` запускать НЕЛЬЗЯ; сборка только
`cargo build --target x86_64-unknown-uefi` + ручной копирование EFI в `boot_dir`;
загрузка через UEFI Shell (`FS0:\EFI\BOOT\BOOTX64.EFI`).

Полностью — `ENVIRONMENT.md`.

---

## 6. Где что лежит

```
D:\Experiment\
├── Основа.md, Интеграция_Ядра.md, Roadmap_PureMind.md   # концепция + стратегия
├── Важно.md                                             # внешняя рецензия проекта (2026-10-24)
├── archive\                                             # ← устаревшие / перекрытые хабом документы
├── .mcp\                                                # ⚠️ MCP-инструменты; НЕ читать без разрешения
├── .qwen\                                               # в .gitignore (memory, tmp, lifecycle)
├── .venv\                                               # виртуальное окружение Python (MCP)
├── kernel-master\                                       # Redox OS — референс (чужое)
├── PureMind_Kernel\
│   ├── src\ main.rs, ipc.rs, scheduler.rs, interrupts.rs, stem.rs, allocator.rs,
│   │        sensors.rs, console.rs, efi.rs, paging.rs, gdt.rs   # 11 файлов
│   ├── boot_dir\                                        # FAT-диск QEMU (EFI\BOOT\BOOTX64.EFI)
│   ├── OVMF.fd, run.bat (⚠️ не запускать), qemu_output.log
│   └── DEBT_AND_FAILURES.md                             # канон аварий — не удалять
└── Orchestrator\                                        # ← этот хаб
    ├── CONTEXT.md                                       # ТОЧКА ВХОДА (этот файл) — сводка
    ├── PLAN.md                                          # план: WP-0..WP-20 + статусы
    ├── AGENTS.md                                        # режим оркестратора
    ├── RUNNING.md                                       # запуск и тестирование
    ├── RESEARCH_PAGING.md                               # спайк: разблокировка paging #5 → Ring 3
    ├── CODE_INVENTORY.md                                # устройство src/ + референсы (Redox)
    ├── VALIDATION.md                                    # история QEMU-прогонов по WP
    ├── INVARIANTS.md                                    # блокеры, инварианты, техдолг
    └── ENVIRONMENT.md                                   # среда, .mcp, lifecycle, правила
```
