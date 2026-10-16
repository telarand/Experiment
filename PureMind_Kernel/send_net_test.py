#!/usr/bin/env python3
"""Отправка тестового Ethernet-кадра в гостя Pure Mind OS (WP-10).

QEMU запускается с socket-netdev:
    -netdev socket,id=n0,listen=127.0.0.1:1234 -device e1000,netdev=n0

Протокол socket-netdev поверх TCP: [4 байта длины, big-endian][сам кадр].
Кадр — broadcast (dst FF:FF:FF:FF:FF:FF): только он проходит RX-фильтр e1000
при включенном BAM (broadcast accept mode); unicast фильтруется по MAC
адаптера, multicast — по MPE.

Запускать ПОСЛЕ загрузки ядра (когда в serial-логе видно 'Network neuron
online'). Каждый кадр — отдельное соединение: socket-netdev принимает одно
соединение, а после close слушатель перезаряжается.

Использование:
    python send_net_test.py [count] [payload]
    python send_net_test.py              # 1 кадр, payload PMOS-NET-TEST
    python send_net_test.py 5            # 5 кадров с паузой 1 с
    python send_net_test.py 1 NETPING    # кастомный payload
"""

import socket
import struct
import sys
import time

HOST = "127.0.0.1"
PORT = 1234

# Минимальный кадр Ethernet (без FCS) — 60 байт: 14 заголовок + 46 payload.
DST_BROADCAST = b"\xff" * 6
SRC_MAC = b"\x52\x54\x00\x12\x34\x56"  # любой; QEMU не проверяет источник
ETHERTYPE = 0x1234  # любой; ядро не разбирает кадр, а считает пакеты


def build_frame(payload: bytes) -> bytes:
    frame = DST_BROADCAST + SRC_MAC + struct.pack(">H", ETHERTYPE)
    frame += payload.ljust(46, b".")
    assert len(frame) == 60, len(frame)
    return frame


def main() -> int:
    count = int(sys.argv[1]) if len(sys.argv) > 1 else 1
    payload = sys.argv[2].encode() if len(sys.argv) > 2 else b"PMOS-NET-TEST"

    frame = build_frame(payload)
    header = struct.pack(">I", len(frame))

    for i in range(count):
        with socket.create_connection((HOST, PORT), timeout=5) as sock:
            sock.sendall(header + frame)
        print(f"net test: frame {i + 1}/{count} sent ({len(frame)} bytes)")
        if i + 1 < count:
            time.sleep(1.0)
    return 0


if __name__ == "__main__":
    sys.exit(main())
