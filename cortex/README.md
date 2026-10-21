# cortex — хост-процесс Cortex для PureMind OS

Отправляет кадры `CortexRequest` в гостя QEMU через TCP-канал socket-netdev.
Только `std`, без внешних зависимостей, без async.

## Сборка

```
cargo build --release
```

Готовый бинарь: `target\release\cortex.exe`.

## Запуск QEMU

Гость должен принимать TCP-соединение:

```
-netdev socket,id=n0,listen=127.0.0.1:1234 -device e1000,netdev=n0
```

QEMU принимает **одно** соединение, поэтому Cortex держит одно постоянное
TCP-подключение на все кадры.

## Запуск Cortex

```
cortex.exe
cortex.exe --count 3 --interval 500
cortex.exe --payload "PMOS-CORTEX" --source 192 --target 1 --priority 10
cortex.exe --host 127.0.0.1 --port 1234 --count 1
```

| опция | по умолчанию | смысл |
|---|---|---|
| `--host H` | `127.0.0.1` | хост socket-netdev |
| `--port P` | `1234` | порт socket-netdev |
| `--count N` | `1` | сколько кадров отправить |
| `--interval MS` | `1000` | пауза между кадрами, мс |
| `--payload TEXT` | `PMOS-CORTEX` | текст в payload[0..], обрезается до 32 байт |
| `--source ID` | `192` | source_id (логический id хоста) |
| `--target ID` | `1` | target_id (1 = Thalamus) |
| `--priority P` | `10` | приоритет |
| `-h, --help` | — | справка |

Подключение выполняется с повторами: 60 попыток по 500 мс (≈30 с), каждая
неудачная попытка печатается один раз.

Вывод на каждый кадр:

```
cortex: frame 1/3 sent (66 bytes, payload="PMOS-CORTEX")
```

Коды возврата: `0` — успех, `1` — не удалось подключиться или запись не удалась
(включая broken pipe, когда гость закрыл соединение).

## Формат провода

Транспорт TCP: каждый кадр предваряется 4-байтовой длиной в big-endian —
это длина **только Ethernet-кадра**, без учёта самого префикса.

Ethernet-кадр (без FCS), минимум 60 байт, выравнивается нулями в конце:

| offset | size | значение |
|---|---|---|
| 0  | 6  | dst MAC = `FF FF FF FF FF FF` (broadcast — RX-фильтр e1000 гостя принимает только broadcast) |
| 6  | 6  | src MAC = `52 54 00 12 34 57` |
| 12 | 2  | EtherType = `0x88B5` (big-endian) |
| 14 | 4  | magic = ASCII `PMOS` (`50 4D 4F 53`) |
| 18 | 1  | version = `1` |
| 19 | 1  | signal_type = `8` (CortexRequest) |
| 20 | 2  | reserved = `0` |
| 22 | 4  | source_id, u32 BE (по умолчанию 192) |
| 26 | 4  | target_id, u32 BE (по умолчанию 1 = Thalamus) |
| 30 | 4  | priority, u32 BE (по умолчанию 10) |
| 34 | 32 | payload, заполнен нулями, текст из CLI копируется в начало |
| **66** | | итого, дополнение до 60 не требуется |

## Пример сессии

```
> cortex.exe --count 2 --interval 200 --payload "PING"
cortex: connected to 127.0.0.1:1234 (attempt 1/60)
cortex: frame 1/2 sent (66 bytes, payload="PING")
cortex: frame 2/2 sent (66 bytes, payload="PING")
```

Если QEMU ещё не слушает:

```
cortex: connect attempt 1/60 to 127.0.0.1:1234 failed: ...
cortex: connect attempt 2/60 to 127.0.0.1:1234 failed: ...
...
cortex: could not connect to 127.0.0.1:1234 after 60 attempts (is QEMU listening?)
```
