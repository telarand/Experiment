# ENVIRONMENT: среда разработки и инструменты

> Актуализировано **2026-12-30**. Старая версия (Windows/qwen-эпоха: `.mcp`,
> qemu-mcp, перерождение сессий) — в `archive/ENVIRONMENT_qwen_2026-10-24.md`.

## 1. Инструменты

| Инструмент | Версия/примечание |
| :--- | :--- |
| Rust | **только `nightly-2026-10-25`** — зафиксирован `rust-toolchain.toml` (ядро и `user/`); `rustup` сам скачает при первой сборке. На свежих nightly `compiler_builtins` тянет `fmal`/`rintl` — поэтому `libm_shim.rs` и фиксация версии |
| QEMU | `qemu-system-x86_64` 6.0+ (стенд проверен на 10.x); в BIOS-режиме нужны `seabios`/`vgabios` |
| Python 3 | только стандартная библиотека (`harness.py`) — никаких виртуальных окружений не нужно |
| OVMF | `PureMind_Kernel/OVMF.fd` (для UEFI-режима; в BIOS-режиме не нужен) |

## 2. Команды

```
tools/build.sh                 # ядро + disk.img (BIOS) + puremind_kernel.efi (UEFI)
tools/test.sh                  # полный стенд: оба режима загрузки, все сценарии
python3 -I tools/harness.py --boot bios --scenario neuron --keep --workdir /tmp/pmos
```

Ручной запуск (без стенда) — `RUNNING.md`. Сборка идёт на хосте любой ОС:
ядро — ELF (`x86_64-unknown-none`, SysV ABI); для UEFI-режима конвертер
`elf2efi.py` делает PE. Резервный PE-режим: `tools/use_build_mode.sh pe`.

## 3. Отладка

- **serial-лог** — главный источник: `--keep` оставляет каталог прогона,
  лог в `<workdir>/serial.log`. ⚠️ `grep` по логу — только с `-a` (в логе
  бывают управляющие байты, без `-a` grep молчит).
- **HMP-монитор**: стенд открывает `unix:<workdir>/monitor.sock`;
  полезное: `info registers`, `xp /16gx addr`, `sendkey` (⚠️ нажатия PS/2
  ядро не видит — причина не найдена, см. CONTEXT §5).
- **GDB-стаб QEMU**: `PMOS_QEMU_ARGS="-gdb tcp::1234 -S"` (переменная
  окружения, которую читает `harness.py`) или `-s -S` при ручном запуске;
  подключение `target remote :1234`.
- **watch_write.py** — кто портит память: `python3 tools/watch_write.py <адрес> uefi|bios [timeout]`
  ставит write-watchpoint через GDB-стаб и печатает RIP нарушителя
  (так найден DEBT №27 — прошивка писала в `.bss`).
- **Паника ядра**: `PANIC` + адрес в логе; тройной сбой в BIOS-режиме
  виден как рестарт гостя (стенд ловит «Kernel successfully awake» дважды).

## 4. Правила среды

- Артефакты сборки (`PureMind_Kernel/build/`, `target/`) не коммитятся —
  `disk.img` пересобирается `build.sh` всегда.
- Язык документации и комментариев — русский.
- ОС собирается как bare-metal образ: хост-ОС на результат не влияет;
  вся логика проверяется в QEMU, а не на хосте.
- Ручные скрипты пользователя (например, `PureMind_Kernel/run.bat`) —
  не трогать и не запускать агентам: параметры для стенда берутся из
  `tools/harness.py`.
