# 🚀 Руководство по запуску Pure Mind OS

Это практическое руководство по сборке, запуску и тестированию ядра Pure Mind OS в QEMU.

## 📋 Предварительные требования

### Основные инструменты
- **QEMU** (версия 6.0+) — эмулятор x86_64
- **Python 3.8+** — для тестовых скриптов
- **Rust** (nightly) — для сборки ядра
- **Git** — для работы с репозиторием

### Настройка окружения
```bash
# Активация виртуального окружения проекта
.\.venv\Scripts\activate

# Установка зависимостей (если нужно)
pip install -r requirements.txt
```

## 🔨 Сборка ядра

```bash
# Переход в директорию ядра
cd PureMind_Kernel

# Сборка под UEFI target
cargo build --target x86_64-unknown-uefi

# Копирование сгенерированного ELF в boot-директорию
copy /y target\x86_64-unknown-uefi\debug\puremind_kernel.efi boot_dir\EFI\BOOT\BOOTX64.EFI
```

## 🏃 Запуск в QEMU

### Базовый запуск (только ядро)

```bash
qemu-system-x86_64 \
  -M q35 \
  -bios OVMF_CODE.fd \
  -drive if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd \
  -drive if=pflash,format=raw,readonly=on,file=boot_dir/EFI/BOOT/BOOTX64.EFI \
  -m 512M \
  -cpu host \
  -serial stdio \
  -nographic
```

### Запуск с сетевым адаптером (WP-10)

```bash
qemu-system-x86_64 \
  -M q35 \
  -bios OVMF_CODE.fd \
  -drive if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd \
  -drive if=pflash,format=raw,readonly=on,file=boot_dir/EFI/BOOT/BOOTX64.EFI \
  -m 512M \
  -cpu host \
  -netdev socket,id=n0,listen=127.0.0.1:1234 \
  -device e1000,netdev=n0 \
  -serial stdio \
  -nographic
```

### Использование MCP-сервера `qemu`

Проект предоставляет инструменты `qemu_*` для автоматизации:

```bash
# Запуск VM
qemu_boot name=puremind \
  -M q35 -bios OVMF_CODE.fd \
  -drive if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd \
  -drive if=pflash,format=raw,readonly=on,file=boot_dir/EFI/BOOT/BOOTX64.EFI \
  -m 512M -cpu host -serial stdio -nographic

# Отправка текста в serial-консоль
qemu_serial_send "HELLO WORLD"

# Чтение serial-консоли
qemu_serial

# Сcreenshot VGA-дисплея
qemu_screenshot

# Остановка VM
qemu_stop
```

## 🧪 Тестирование органов чувств

### 1. COM1 (сенсорный нейрон)

```bash
# Отправка текста в гостя
qemu_serial_send "HELLO"

# Ожидаемый вывод:
# - Sensor received: 5 bytes
# - Thalamic routing: com1=[w,w]
```

### 2. Клавиатура PS/2 (WP-7)

```bash
# Отправка нажатий клавиш
qemu_type "HELLO"

# Ожидаемый вывод:
# - Keyboard keys: 5 keys (или больше с учётом Shift)
# - Thalamic routing: kbd=[w,w]
```

### 3. Диск ATA PIO (WP-8)

```bash
# Запуск ядра с диском
qemu_boot name=puremind-disk \
  -drive file=boot.img,if=ide \
  ...

# Ожидаемый вывод:
# - Disk sectors read: 871 sectors
# - Thalamic routing: disk=[w,w]
```

### 4. Сеть e1000 (WP-10)

```bash
# Запуск ядра с сетью
qemu_boot name=puremind-net \
  -netdev socket,id=n0,listen=127.0.0.1:1234 \
  -device e1000,netdev=n0 \
  ...

# Отправка тестового пакета (в другом терминале)
python PureMind_Kernel/send_net_test.py

# Ожидаемый вывод:
# - Network packets received: N packets
# - Thalamic routing: net=[w,w]
```

### 5. Host-Кора (WP-12)

Кора вынесена из ядра в host-приложение `cortex` (`D:\Experiment\cortex`,
Rust std). Оно подключается к QEMU socket-netdev `127.0.0.1:1234` и шлёт
кадры с EtherType `0x88B5` и magic `PMOS` — ядро отличает их от прочего
трафика и заворачивает в IPC как `CortexRequest` (отдельный синапс-путь
`cortex=[w,w]`, не пересекается с сенсорным `net=[w,w]`).

```bash
# Запуск ядра с сетью (как в разделе 4), затем — Кора:
cd D:\Experiment\cortex
cargo run --release -- --count 3 --interval 1000 --payload CORTEX-PING

# Ожидаемый вывод в serial:
# - net: N packets received, 0 errors, M cortex frames
# - thalamic routing: ... net=[1,1] cortex=[w,w]
```

⚠️ socket-netdev принимает **одно** соединение: пока `cortex` держит канал,
`send_net_test.py` подключиться не сможет (и наоборот). На время теста
сетевого органа чувств закрывайте `cortex`.

Wire-формат кадра (big-endian, 66 байт) описан в `Orchestrator/CONTEXT.md`
§4 (блок WP-12) и в `cortex/README.md`.

### 6. Стресс-тест и полный цикл обучения (WP-15)

Связка «загрузка ядра → сенсоры → host-Кора → задачи → обратная связь»:

```bash
# 1. Загрузка ядра с сетью (как в разделе 4 или 5)
# 2. Стресс-тест: 4 JSON-задачи (3 успеха + 1 провал)
cd D:\Experiment\cortex
cargo run --release -- --tasks D:\Experiment\.qwen\tmp\stress_tasks --interval 1000

# Ожидаемый вывод в serial:
# - thalamic routing: ... cortex=[5,6]
# - (baseline cortex=[1,1] → каждая задача: +1/[10] через Таламус,
#   успех +2/[11], провал -1/[11])
```

Стресс-задачи создаются вручную (формат JSON — см. `cortex/README.md`) или
используются примеры `cortex/tasks/sample-*.json`. Типичный набор:
```json
{"task_id":1,"command":"cmd /C echo stress_ok","expect":0}
{"task_id":2,"command":"cmd /C exit /B 0","expect":0}
{"task_id":3,"command":"cmd /C exit /B 1","expect":0}
{"task_id":4,"command":"cmd /C echo chain_ok && echo done","expect":0}
```
Первый провал (`task 3`) ослабит путь `[11]` на 1; остальные успехи
усилят его на 2 каждый — итого cortex=[5,6].

## 🐛 Отладка

### QEMU с отладкой GDB

```bash
# Запуск QEMU с включённым GDB-стабом
qemu-system-x86_64 \
  -M q35 -bios OVMF_CODE.fd \
  -drive if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd \
  -drive if=pflash,format=raw,readonly=on,file=boot_dir/EFI/BOOT/BOOTX64.EFI \
  -m 512M -cpu host \
  -s -gdb tcp::1234 \
  -serial stdio -nographic
```

Затем подключиться через GDB:
```bash
gdb-multiarch
(gdb) target remote localhost:1234
(gdb) continue
```

### Использование MCP-сервера `qemu-gdb`

```bash
# Подключение к GDB-стабу QEMU
gdb_attach(port=1234)

# Чтение регистров
gdb_regs

# Чтение памяти
gdb_read(addr=0x12345678)

# Установка точки останова
gdb_break(addr=0x12345678)

# Продолжение выполнения
gdb_continue
```

## 📊 Мониторинг состояния

### Serial-лог

Анализируйте вывод COM1 для отладки:
```bash
# В режиме реальной сборки
tail -f /dev/null  # или используйте qemu_serial для просмотра
```

### Ключевые маркеры в логе

- `Hello, Pure Mind OS!` — ядро запустилось
- `Plasticity Test Finished` — фаза обучения завершена
- `Sensor neuron online` — сенсор активен
- `Keyboard neuron online` — клавиатура активна
- `Disk neuron online` — диск активен
- `Network neuron online` — сеть активна
- `Thalamic routing: ...` — маршрутизация сигналов

## ⚠️ Частые проблемы и решения

### Проблема: `unwinding panics are not supported without std`

**Решение:** Всегда используйте `--target x86_64-unknown-uefi`.

### Проблема: Ядро не загружается в OVMF

**Решение:** Проверьте, что `BOOTX64.EFI` находится в `boot_dir/EFI/BOOT/`.

### Проблема: Сетевой сенсор не работает

**Решение:** Убедитесь, что:
1. QEMU запущен с параметром `-netdev socket,id=n0,listen=127.0.0.1:1234`
2. Скрипт `send_net_test.py` запущен и соединяется на тот же порт
3. В `main.rs` нейрон сети активирован (`wake_up(6)`)

### Проблема: Сенсоры не видны в таламической маршрутизации

**Решение:** Проверьте, что в финальном цикле `main.rs` вызывается `wake_up()` для каждого сенсора.

## 📚 Дополнительные ресурсы

- `Orchestrator/CONTEXT.md` — полный технический контекст проекта
- `Orchestrator/PLAN.md` — план разработки и статусы WP
- `Orchestrator/WP-10-net-research.md` — research-спайк по сети e1000
- `.qwen/projects/d--experiment/memory/` — память проекта

## 🤝 Вклад

При добавлении нового органа чувств:
1. Обновите `RUNNING.md` с инструкциями по тестированию
2. Добавьте секцию в `Orchestrator/CONTEXT.md`
3. Обновите `Orchestrator/PLAN.md` с новым статусом WP

---

> **Примечание:** Это руководство предполагает, что вы работаете в проекте Pure Mind OS и имеете доступ к необходимым инструментам. Следуйте инструкциям из `QWEN.md` для работы с MCP-серверами.
