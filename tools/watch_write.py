#!/usr/bin/env python3
"""Отладка: найти, кто пишет в адрес памяти ядра (write-watchpoint).

Команды `watch` в мониторе QEMU нет, но есть GDB-стаб: скрипт говорит с ним
удалённым протоколом (без gdb), ставит watchpoint на запись и печатает
регистры и код в месте каждой записи. Так найден DEBT №27: секцию `.reloc`
на начало .bss клала прошивка.

    PMOS_QEMU_ARGS=... python3 tools/watch_write.py 0x1009f040 uefi   # или bios

Адрес берётся из `nm -n build/puremind_kernel.elf | grep ИМЯ_СТАТИКИ`.
Запускает QEMU с `-S` (на паузе), нужна свободный порт 1234.
"""
import os, shutil, socket, struct, subprocess, sys, time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
K = ROOT / "PureMind_Kernel"
ADDR = int(sys.argv[1], 16)
MODE = sys.argv[2] if len(sys.argv) > 2 else "uefi"
LIMIT = float(sys.argv[3]) if len(sys.argv) > 3 else 150
wd = Path("/tmp/pmos-gdbw"); shutil.rmtree(wd, ignore_errors=True); (wd / "boot/EFI/BOOT").mkdir(parents=True)
shutil.copyfile(K / "build/puremind_kernel.efi", wd / "boot/EFI/BOOT/BOOTX64.EFI")
cmd = ["qemu-system-x86_64", "-m", "512M", "-display", "none", "-no-reboot",
       "-serial", f"file:{wd / 'serial.log'}", "-gdb", "tcp::1234", "-S"]
if MODE == "bios":
    cmd += ["-drive", f"file={K / 'build/disk.img'},format=raw"]
else:
    cmd += ["-bios", str(K / "OVMF.fd"), "-drive", f"file=fat:rw:{wd / 'boot'},format=raw"]
proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                        env=dict(os.environ))
time.sleep(1.0)
s = socket.create_connection(("127.0.0.1", 1234)); s.settimeout(2.0)
buf = b""
def send(data):
    ck = sum(data.encode()) & 0xFF
    s.sendall(f"${data}#{ck:02x}".encode())
def recv():
    global buf
    while True:
        i = buf.find(b"$")
        j = buf.find(b"#", i + 1) if i >= 0 else -1
        if i >= 0 and j >= 0 and len(buf) >= j + 3:
            pkt = buf[i + 1:j].decode(); buf = buf[j + 3:]; return pkt
        try:
            chunk = s.recv(65536)
        except socket.timeout:
            return None
        if not chunk:
            return None
        buf += chunk
def cmd_(c, timeout_ok=True):
    send(c); r = recv(); return r
print("Z2:", cmd_(f"Z2,{ADDR:x},8"))
t0 = time.time()
send("c")
hits = 0
last = 0
while hits < 6 and time.time() - t0 < LIMIT:
    r = recv()
    if r is None:
        if proc.poll() is not None:
            print("QEMU exited"); break
        # периодически печатаем хвост serial, чтобы видеть ход загрузки
        try:
            txt = (wd / "serial.log").read_bytes().decode(errors="replace").replace("\r", "")
            lines = [l for l in txt.splitlines() if l.strip()]
            if len(lines) != last:
                print(f"[{time.time() - t0:5.1f}s] serial: ...{lines[-1][:70]!r}"); last = len(lines)
        except OSError:
            pass
        continue
    hits += 1
    regs = cmd_("g") or ""
    raw = bytes.fromhex(regs)
    names = ["rax","rbx","rcx","rdx","rsi","rdi","rbp","rsp","r8","r9","r10","r11","r12","r13","r14","r15","rip"]
    vals = {n: struct.unpack_from("<Q", raw, 8 * i)[0] for i, n in enumerate(names)}
    mem = cmd_(f"m{ADDR:x},8") or ""
    ins = cmd_(f"m{vals['rip']:x},12") or ""
    print(f"--- hit {hits} at {time.time() - t0:.1f}s: RIP={vals['rip']:#x} value={mem}")
    print("    ", " ".join(f"{n}={vals[n]:#x}" for n in ("rax","rbx","rcx","rdx","rsi","rdi","rsp") if vals[n]))
    print("     code@rip:", ins)
    send("c")
cmd_("D")
proc.kill()
