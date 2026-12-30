# WP-10 research-спайк: сеть (e1000, MMIO) — аппаратный рецепт

Источник: background-спайк (general-purpose), все факты подтверждены исходниками QEMU master
(`hw/net/e1000*.c/.h`, `net/socket.c`). Спайк завершён 2026-10-14.

## 1. Рекомендация: e1000, не virtio-net

e1000 (82540EM). Аргументы:

1. **Один регистр включает приём** (`RCTL = EN|BAM|SECRC` после настройки кольца). У virtio-net
   нужно: ACK_FEATURES, QueueSel, QueueNum, DescLow/High, AvailLow/High, UsedLow/High (три кольца),
   затем DriverOK.
2. **Одно кольцо вместо трёх** + поллинг бита DD.
3. **Канонический рецепт osdev**, плюс константы сняты прямо с исходников QEMU (= наше «железо»).

virtio-net лучше по производительности, но критерий спайка — минимум шагов до первого пакета.
(virtio ID для справки: legacy net `0x1AF4:0x1000`.)

## 2. Строка extra_args для qemu_boot

```text
-bios D:\Experiment\PureMind_Kernel\OVMF.fd -drive file=fat:rw:D:\Experiment\PureMind_Kernel\boot_dir,format=raw -netdev socket,id=n0,listen=127.0.0.1:1234 -device e1000,netdev=n0
```

- `id=n0` обязательно — на него ссылается `netdev=n0` в `-device`.
- **Порядок важен:** `-netdev` строго **до** `-device`.
- `socket,listen=` — единственный способ влить сырой кадр в гостя без TX со стороны ядра.
  Линк у socket-netdev поднят всегда.

## 3. PCI-пробинг через 0xCF8/0xCFC

```
addr = 0x8000_0000 | (bus << 16) | (dev << 11) | (func << 8) | (offset & 0xFF_FFFC)
```
Бит 31 = CONFIG_ENABLE; offset обязательно выровнен по 4. Данные — 32 битами через 0xCFC.

Константы: e1000 = vendor **0x8086**, device **0x100E** (82540EM).

```
for dev in 0..32, func in 0..8:           # bus 0
  v = pci_read32(0, dev, func, 0x00)
  if (v & 0xFFFF) == 0xFFFF { continue }  # пустой слот
  if v == 0x8086_100E { found }
```
Доп. проверка: смещение 0x08 → `(v >> 16) & 0xFFFF == 0x0200` (network/ethernet).

BAR0 (MMIO-база), смещение 0x10: `mmio_base = bar0 & 0xFFFF_FFF0`.
BAR0 e1000 — 32-битный memory-BAR размером **0x20000 (128 KiB)**. OVMF назначает BAR сама —
probe размера не нужен, но проверить `mmio_base != 0` и напечатать.

PCI Command (обязательно): `pci_write32(..., 0x04, cmd | 0x07)` — IO|MEM|BUS_MASTER.

## 4. Инициализация приёма (поллинг)

Смещения: `CTRL 0x00000`, `STATUS 0x00008` (RO), `IMC 0x000D8`, `RCTL 0x00100`,
`RDBAL 0x02800`, `RDBAH 0x02804`, `RDLEN 0x02808`, `RDH 0x02810`, `RDT 0x02818`.

Порядок записи:
```text
1. RCTL = 0                     # приём выключить на время настройки
2. IMC = 0xFFFF_FFFF            # маскировать все прерывания
3. RDBAH = 0
4. RDBAL = ring_phys
5. RDLEN = 128                  # 8 дескрипторов × 16 байт
6. заполнить кольцо: desc[i].buffer_addr = buf_phys[i]
7. RDH = 0
8. RDT = 7                      # !!! RDT ≠ RDH — иначе кольцо «полное»
9. RCTL = 0x0400_8002           # EN | BAM | SECRC
```

`RCTL = 0x04008002`: `EN=0x02`, `BAM=0x8000` (broadcast), `SECRC=0x04000000` (обязательно!),
`SZ_2048=0` (BSEX=0 → размер буфера 2048).

STATUS читать не нужно — link-up QEMU выставляет сам.

## 5. RX-дескриптор и алгоритм поллинга

Legacy RX-дескриптор, 16 байт:
```c
uint64_t buffer_addr; // +0  физ. адрес буфера пакета
uint16_t length;      // +8  длина DMA'ed данных
uint16_t csum;        // +10
uint8_t  status;      // +12
uint8_t  errors;      // +13
uint16_t special;     // +14
```
Статус-биты: `DD 0x01`, `EOP 0x02`, `IXSM 0x04`.

```text
i = next_to_check
loop:
  st = volatile_read(ring + i*16 + 12)
  if st & 0x01 == 0 { break }
  len = volatile_read(ring + i*16 + 8)
  data = desc[i].buffer_addr
  → SignalType::Data в ящик 1 (payload[0..len], обрезая до 32)
  volatile_write(ring + i*16 + 12, 0)   # очистить DD
  RDT = i                               # вернуть дескриптор железу
  i = (i + 1) % 8; next_to_check = i
```
`next_to_check` — в состоянии нейрона (под spin::Mutex). RDH драйверу трогать не нужно.
Минимум дескрипторов — 8.

## 6. Буферы

- **Кольцо:** 8 × 16 = 128 байт, `repr(align(128))`.
- **Буферы пакетов:** 8 × 2048 = 16 KiB, `repr(align(16))`.
- **Статика в sensors.rs, НЕ аллокатор.** (а) адрес кольца фиксирован на всё время жизни
  устройства и известен до старта нейрона; (б) `allocate_stack_for` не гарантирует
  непрерывности слотов; (в) 16 KiB = 4 слота 16-слотной кучи, где уже 5–7 слотов под стеки.
  Шаблон — как `HEAP` в allocator.rs: иммутабельный `static` + сырые указатели + spin::Mutex.
- **Физические адреса:** paging выключен → виртуальный = физический; QEMU без IOMMU
  отображает DMA тождественно. `RX_RING.0.as_ptr() as usize` — это и есть DMA-адрес.

## 7. Inline-asm: read_port_u32 / write_port_u32

```rust
#[inline]
unsafe fn read_port_u32(port: u16) -> u32 {
    let value: u32;
    unsafe { core::arch::asm!(
        "in eax, dx", out("eax") value, in("dx") port,
        options(nomem, nostack, preserves_flags)); }
    value
}

#[inline]
unsafe fn write_port_u32(port: u16, value: u32) {
    unsafe { core::arch::asm!(
        "out dx, eax", in("dx") port, in("eax") value,
        options(nomem, nostack, preserves_flags)); }
}
```
Тот же стиль, что у существующих read_port_u8/write_port_u8. MMIO — через
`core::ptr::read_volatile`/`write_volatile` по физ. адресу (как read_lapic32/write_lapic32).

## 8. Как отправить тестовый пакет в гостя

qemu-mcp не умеет слать сетевые пакеты — используем socket netdev.
Протокол socket-netdev поверх TCP: **`[4 байта длины, big-endian][сам кадр]`**.

Фрейм **broadcast** (`dst FF:FF:FF:FF:FF:FF`) — единственный проходит RX-фильтр при BAM.

```python
# send_net_test.py — запустить на хосте ПОСЛЕ загрузки ядра
import socket, struct
s = socket.create_connection(("127.0.0.1", 1234), timeout=5)
frame = b"\xff\xff\xff\xff\xff\xff"          # dst: broadcast -> проходит фильтр по BAM
frame += b"\x52\x54\x00\x12\x34\x56"         # src (любой)
frame += struct.pack(">H", 0x1234)           # ethertype (любой)
frame += b"PMOS-NET-TEST".ljust(46, b".")    # payload -> 60 байт
assert len(frame) == 60
s.sendall(struct.pack(">I", len(frame)) + frame)
s.close()
```
Socket-netdev принимает одно соединение; после close слушатель перезаряжается.

## 9. Подводные камни QEMU

1. **`RDH == RDT` = кольцо ПОЛНОЕ, а не пустое.** После сброса RDH=0, RDT=0 → приём молча
   отключён. Обязательно `RDT = NUM-1` (7). **Главный грабли.**
2. **`PCI_COMMAND_MASTER` обязателен** — без него `can_receive` = false, пакеты дропаются.
3. **`STATUS.LU` (0x02) выставлен QEMU при сбросе**, socket/user netdev его не сбрасывает.
   Диагностика: напечатать `STATUS & 0x02`; если 0 — `set_link n0 on` через QMP.
4. **`SECRC` почти обязателен.** Без него `desc.length` = размер кадра + 4 (мусорный хвост).
5. **RX-фильтр:** broadcast по BAM; unicast только по MAC адаптера или UPE (0x08);
   multicast по MPE (0x10). Кадр «в никуда» дропается без следа. Тестируем broadcast'ом.
6. **LPE=0** → кадры длиннее 1518 дропаются как oversized. Тест-кадры ≤ 1518 — ОК.
7. **Не возвращать дескрипторы → переполнение.** Двигать RDT после каждого обработанного
   дескриптора — обязательно.
8. **RDLEN обязан быть кратным 16** (оборот RDH: `if (++RDH * 16 >= RDLEN) RDH = 0`).
9. QEMU не смотрит на приходящий DD — он его стирает, пишет данные, ставит `DD|EOP|IXSM`.
10. **Прерывания не нужны.** После сброса IMS = 0 → INTx не подтверждается. Запись
    `IMC = 0xFFFFFFFF` — для надёжности (в IDT на всех векторах default_handler = вечный
    spin_loop; 8259 замаскирован ядром).
11. **MMIO-доступы — строго 32-битные volatile** по смещениям < 0x20000.
12. **BAR0 может быть 0**, если firmware не назначила — OVMF назначает всегда, но проверить.

## 10. Не подтверждено прогоном / риски

- **Пункт 3 (STATUS.LU у socket-netdev)** — вывод из чтения исходников, не проверен в QEMU.
- **Не проверено:** не попытается ли OVMF (SnpDxe + efi-e1000.rom) поднять свой SNP-стек на NIC.
  Сетевая загрузка не входит в boot-order (Shell → FS0), так что SNP не инициализируется.
  Риск низкий; если приём молчит — проверить первым делом (прочитать RCTL обратно).
- **Не проверено:** точный слот PCI для `-device e1000` — **только сканирование по
  vendor/device id**, никаких хардкодов.
- qemu_type/QMP не доставляют сетевые кадры — тестирование только через socket-netdev (§8).

## 11. Интеграционные константы для sensors.rs

По шаблону существующих органов:
- `pub const NET_NEURON_ID: NeuronId = 6;` (слот 6, после диска WP-8 = 5; MAX_NEURONS = 8)
- `THALAMUS_NEURON_ID = 1`, `SENSOR_SIGNAL_PRIORITY = 10` (переиспользовать)
- `pub static NET_PACKETS: AtomicU64`
- `pub extern "C" fn net_task()` с тем же ритмом: drain кольца → Data в ящик 1
  (payload[0..] — первые байты кадра) → wake_up(1) → sleep(6) + int 0x40
- Инициализацию PCI/MMIO (§3–4) делать **один раз** при первом запуске задачи
  (AtomicBool-сторож, как ensure_fifo_enabled), до первого sleep.
- SYNAPSES: добавить пару `SynapseWeight::new(6, 1)` [8] + `SynapseWeight::new(1, 2)` [9] —
  под это нужно расширить массив с 8 до 10 и обновить маршрутизацию Таламуса/Коры
  (match source_id → 8, payload[1] → 9) и печать `thalamic routing` в main.

**Успех WP-10:** после `Plasticity Test Finished` запускаешь `send_net_test.py` → serial
показывает растущий NET_PACKETS и первое слово кадра (PMOS-NET-TEST) в payload, сигнал доходит
до Коры (укрепление сенсорного синапса). Прогон до маркера идентичен baseline WP-9.
