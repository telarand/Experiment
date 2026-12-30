# 🚀 Руководство по запуску Pure Mind OS

Это практическое руководство по сборке, запуску и тестированию ядра Pure Mind OS в QEMU.

## ⚡ Быстрый старт (Linux/macOS, 2026-12-29)

Нужны `qemu-system-x86_64` (с `seabios`/`vgabios`-rom), `rustup`, Python 3.

```
tools/build.sh     # ядро → PureMind_Kernel/build/puremind_kernel.efi + disk.img
tools/test.sh      # программа Ring 3 + ядро + все сценарии стенда в ОБОИХ режимах
```

Один сценарий с сохранением каталога прогона (serial-лог — `serial.log`):

```
python3 tools/harness.py --scenario ring3 --workdir /tmp/pmos --keep
python3 tools/harness.py --boot bios --scenario smoke --keep   # собственный загрузчик
```

Сценарии: `smoke` (контур, органы чувств), `ring3` (Кора в Ring 3,
изоляция, энергия), `memory` (память на диске; QEMU запускается дважды с
одним raw-образом `brain.img`), `learning` (затухание и конкуренция путей),
`programs` (только `--boot bios`: программы Ring 3 читаются из магазина на
диске; вариант программы с меткой `PMOS_PROGRAM_TAG=updated` записывается
на диск без пересборки ядра, второй прогон — с испорченной записью магазина),
`neuron` (Этап IX: порог и суммация — `neuron 2: subthreshold … < 800` и
`neuron 2: fired … >= 800`; рост пути по Хеббу; `limbic: dopamine +4` и
`limbic: N recent paths credited`; после `X` — `limbic: fear … thresholds
halved` и срабатывание при пороге 400; `S` — `sleep pressure N -> 0`),
`conditioning` (только `--boot bios`, Этап VIII: два прогона с одним
`brain.img` — в первом мир «награждает» сектор 1002, во втором — 1000; Кора
учится, привычка формируется, сохраняется при «сне», восстанавливается,
угасает и заменяется новой).
Ввод в COM1 идёт через serial-сокет QEMU.

**Магазин программ** (WP-26) лежит на диске с LBA 2048: заголовок
`PMOSPROG` и слоты образов по 64 сектора. Записывает `tools/mkdisk.py
kernel.elf disk.img program.elf ...` (build.sh передаёт туда
`user/cortex_user.elf`). Программы должны линковаться как PIE
(`user/.cargo/config.toml`): загрузчик применяет их перемещения для сдвига
окна и отказывается грузить образ с абсолютными адресами линковки.

**Мир для обучения** (Этап VIII): секторы 1000..1003 системного диска;
`PROBE` (действие syscall №3) возвращает status 0, если сектор начинается
меткой `PM`. Стенд (`scenario_conditioning`) ставит метку в нужный сектор
сам; вручную — запишите `PM` в начало сектора 1000+k образа диска и пошлите
`t` в COM1. Диск памяти (primary slave, `brain.img`): секторы 0–1 — веса
синапсов, 2 — привычки (`PMHAB`), 16+ — блоки памяти программ (16 — нейрон 7).

**Диагностика мозга** (Этап IX): `vitals: … p=[…] fired=[…]` — потенциалы
нейронов 0..8 и число их спайков; `thalamic routing: com1=[w1,w2] kbd=…
disk=… net=… cortex=… user=[…]` — эффективности синапсов (100..=1000;
врождённые дуги 1000, наивные пути 400). Строки `neuron N: fired/subthreshold`
и `limbic: …` пишутся нейронами в буфер и выводятся главной нитью — из
нейронов в консоль не пишут (иначе рвутся строки программы Коры).

**Бюджет ядра**: загрузчик читает LOAD-часть ядра с LBA 64, 1536 секторов
(768 КиБ) — `KERNEL_SECTORS` в `tools/boot.S`, `tools/mkdisk.py` и
`KERNEL_FILE_SECTORS` в `bios.rs` должны совпадать. Если ядро вырастет,
`mkdisk` остановит сборку (раньше отказ глотался — DEBT №29).

**Два режима загрузки** (`--boot uefi|bios`, по умолчанию uefi):
- `uefi` — прошивка OVMF грузит `BOOTX64.EFI` с FAT-диска (исторический путь);
- `bios` — **собственный загрузчик** (`tools/boot.S` + `tools/mkdisk.py`,
  продукт `PureMind_Kernel/build/disk.img`): SeaBIOS → stage2 → long mode →
  ядро, без OVMF и без конвертера elf2efi. Ручной запуск: 
  `qemu-system-x86_64 -m 512M -drive file=PureMind_Kernel/build/disk.img,format=raw -serial stdio`.
  В BIOS-режиме таймер калибруется так же, но фазы дольше — таймауты стенда
  рассчитаны на это.

### Ловушки среды (проверено на себе)

- **Ядро — ELF**: `tools/build.sh` собирает `x86_64-unknown-none` и конвертирует
  `tools/elf2efi.py`; база линковки `0x10000000` должна быть свободна в RAM
  гостя (иначе образ грузится в другое место и ядро падает). Резервный режим
  PE: `tools/use_build_mode.sh pe`.
- **Инструмент**: только `nightly-2026-10-25` из `rust-toolchain.toml` — на
  свежих nightly `compiler_builtins` тянет `fmal`/`rintl` (см. `libm_shim.rs`).
- **OVMF + serial-сокет**: не подключайтесь к сокету до окончания загрузки
  прошивки — её консоль замирает. И обязательно читайте сокет, иначе QEMU
  снимает бит «UART готов» и ядро останавливается в опросе.
- **QEMU без root**: пакеты `qemu-system-x86` и `seabios` можно распаковать
  (`dpkg-deb -x`) в домашний каталог и запускать с `LD_LIBRARY_PATH` и `-L`.
- **Диск памяти** — primary slave: `-drive file=brain.img,format=raw,if=ide,index=1`.

## Предварительные требования

- `qemu-system-x86_64` 6.0+ (BIOS-режиму нужны `seabios`/`vgabios`-rom),
- `rustup` (инструмент скачается сам из `rust-toolchain.toml`),
- Python 3 (только стандартная библиотека).

Без root QEMU ставится распаковкой: `dpkg-deb -x qemu-system-x86_*.deb ~/qemu`
затем `LD_LIBRARY_PATH=~/qemu/usr/lib/x86_64-linux-gnu ~/qemu/usr/bin/qemu-system-x86_64 -L ~/qemu/usr/share/qemu …`.

## Ручной запуск (без стенда)

```
# BIOS — собственный загрузчик, системный диск build/disk.img:
qemu-system-x86_64 -m 512M -drive file=PureMind_Kernel/build/disk.img,format=raw \
  -serial stdio -monitor unix:/tmp/mon.sock,server,nowait

# UEFI — прошивка OVMF, образ с FAT-диска:
qemu-system-x86_64 -m 512M -bios PureMind_Kernel/OVMF.fd \
  -drive file=fat:rw:PureMind_Kernel/boot_dir,format=raw -serial stdio

# Диск памяти (для сна/памяти и обучения) — primary slave:
#   -drive file=brain.img,format=raw,if=ide,index=1
# GDB-стаб: -gdb tcp::1234 -S  (или PMOS_QEMU_ARGS для стенда)
```

## Мониторинг: маркеры serial-лога

| Маркер | Значение |
| :--- | :--- |
| `Kernel successfully awake` | ядро живо (в BIOS-режиме дважды = перезагрузка) |
| `memory: fresh brain / restored N paths` | диск памяти пуст / состояние восстановлено |
| `habits: none / restored N` | привычек нет / восстановлены (`PMHAB`) |
| `programs: N from disk store` / `… built-in copy` | магазин прочитан / резерв |
| `Plasticity Test Finished` | самопроверка контура завершена |
| `vitals: states=… p=[…] fired=[…]` | состояния нейронов, потенциалы, спайки |
| `thalamic routing: com1=[…] kbd=… disk=… net=… cortex=… user=[…]` | эффективности синапсов |
| `neuron N: fired/subthreshold` | спайки и подпороговые импульсы (Этап IX) |
| `limbic: dopamine …` / `limbic: fear …` | выбросы модуляторов |
| `sleep: consolidated … memory saved …` | сон: консолидация и сохранение |
| `Emergency: exception #N` | рефлекс: сбой нейрона перезапущен |

⚠️ Лог содержит управляющие байты: `grep` — только с `-a`.

## Органы чувств вручную

- **COM1**: стенд шлёт байты в serial-сокет (`<workdir>/serial.sock`); вручную —
  `-serial stdio` и просто печатать. Реакция: `sensor: N bytes received`,
  затем `thalamic routing: com1=[…]`.
- **Клавиатура PS/2**: код есть, но сценария нет — `sendkey` через HMP ядро
  не замечает (причина не найдена, см. CONTEXT §5).
- **Диск ATA**: счётчик `disk: N sectors read, 0 errors` растёт сам (нейрон
  читает сектор 0).
- **Сеть e1000 и host-Кора** (`cortex/`, кадры EtherType 0x88B5 + magic
  `PMOS`): код Этапа V, стендом не проверяется; запуск с NIC —
  `-netdev socket,id=n0,listen=127.0.0.1:1234 -device e1000,netdev=n0`,
  кадры шлёт `PureMind_Kernel/send_net_test.py` (протокол `[4 байта длины BE][кадр]`,
  broadcast) или `cortex` (⚠️ socket-netdev принимает одно соединение).
  Wire-формат — `cortex/README.md`.

## Частые проблемы

| Симптом | Причина/решение |
| :--- | :--- |
| ядро «работает как старая версия» | пересоберите диск: `tools/build.sh` (отказ `mkdisk` теперь останавливает сборку — DEBT №29) |
| `LOAD-часть ядра больше … КиБ` | ядро превысило бюджет 1536 секторов — синхронно поднять `KERNEL_SECTORS` в `boot.S`/`mkdisk.py` и `KERNEL_FILE_SECTORS` в `bios.rs` |
| двойное `Kernel successfully awake` | перезагрузка гостя (Triple Fault?) — смотрите конец лога и `Emergency` |
| `unwinding panics are not supported` | сборка не тем инструментом: только `nightly-2026-10-25` (`rust-toolchain.toml`) |
| QEMU замирает при подключении к serial | не подключайтесь к сокету до конца загрузки прошивки; и обязательно дренируйте сокет |
| таймаут стенда в BIOS-режиме | фазы дольше (без OVMF) — таймауты уже учтены; при повторе смотрите serial.log |

## Дополнительные ресурсы

- `Orchestrator/CONTEXT.md` — что работает и что нет
- `Orchestrator/CODE_INVENTORY.md` — исходники и раскладка дисков
- `Orchestrator/INVARIANTS.md` — инварианты (правки трамплина, локов, handoff)
- `PureMind_Kernel/DEBT_AND_FAILURES.md` — канон аварий
- `archive/` — устаревшие документы (включая Windows/qwen-эпоху)
