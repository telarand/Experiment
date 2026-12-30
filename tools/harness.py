#!/usr/bin/env python3
"""Автоматический стенд проверки Pure Mind OS в QEMU.

Только стандартная библиотека Python. Стенд сам собирает загрузочный каталог,
запускает QEMU, читает serial-лог гостя, посылает ввод в COM1 и проверяет
утверждения сценария. Каждая проверка печатает PASS или FAIL; код возврата
ненулевой, если хотя бы одна проверка не прошла.

    python3 tools/harness.py --kernel build/puremind_kernel.efi --scenario smoke

Сценарии описаны в `SCENARIOS` внизу файла. Новые возможности ядра должны
добавлять сюда сценарий, прежде чем о них что-то пишется в документации.
"""
import argparse
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
KERNEL_DIR = REPO / "PureMind_Kernel"

# Пути к инструментам можно переопределить переменными окружения.
QEMU = os.environ.get("QEMU", "qemu-system-x86_64")
OVMF = os.environ.get("OVMF", str(KERNEL_DIR / "OVMF.fd"))


class Guest:
    """Один запуск QEMU с логом serial-порта и сокетом для ввода в COM1.

    boot_mode: "uefi" — прошивка OVMF грузит BOOTX64.EFI с FAT-диска;
    "bios" — собственный загрузчик (tools/boot.S) с build/disk.img,
    без OVMF: так проверяется WP-25.
    """

    def __init__(self, kernel_efi, workdir, extra_args=(), brain_img=None,
                 boot_mode="uefi", disk_img=None):
        self.workdir = Path(workdir)
        self.workdir.mkdir(parents=True, exist_ok=True)
        self.log_path = self.workdir / "serial.log"
        sock_path = self.workdir / "serial.sock"
        for stale in (self.log_path, sock_path):
            if stale.exists():
                stale.unlink()
        cmd = [QEMU, "-m", "512M"]
        if boot_mode == "bios":
            # Свой образ диска (сценарий `programs` меняет магазин программ)
            # или собранный по умолчанию.
            disk = Path(disk_img) if disk_img else KERNEL_DIR / "build" / "disk.img"
            if not disk.exists():
                raise SystemExit(
                    f"нет {disk} — соберите BIOS-диск (tools/build.sh)")
            cmd += ["-drive", f"file={disk},format=raw"]
        else:
            boot = self.workdir / "boot" / "EFI" / "BOOT"
            boot.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(kernel_efi, boot / "BOOTX64.EFI")
            cmd += [
                "-bios", OVMF,
                "-drive", f"file=fat:rw:{self.workdir / 'boot'},format=raw",
            ]
        cmd += [
            "-display", "none", "-no-reboot",
            "-chardev", f"socket,id=ser0,path={sock_path},server=on,wait=off,"
                        f"logfile={self.log_path}",
            "-serial", "chardev:ser0",
        ]
        if brain_img is not None:
            cmd += ["-drive", f"file={brain_img},format=raw,if=ide,index=1"]
        cmd += list(extra_args)
        # Отладочные флаги QEMU извне: PMOS_QEMU_ARGS="-d int -D qemu.log".
        cmd += os.environ.get("PMOS_QEMU_ARGS", "").split()
        self.monitor_path = self.workdir / "monitor.sock"
        cmd += ["-monitor", f"unix:{self.monitor_path},server,nowait"]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.PIPE)
        self.sock = None
        self.sock_path = sock_path
        # Подключаться к сокету заранее нельзя: пока OVMF видит
        # подключённого клиента на serial, её консоль замирает и загрузка
        # не идёт. Подключаемся лениво — при первой посылке ввода.

    def _connect(self):
        if self.sock is not None:
            return
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(str(self.sock_path))
        # Гость обязан иметь возможность писать в serial всегда: если клиент
        # не читает, буфер сокета переполняется, QEMU снимает бит «передатчик
        # пуст» и ядро зависает в цикле опроса UART. Поэтому всё, что идёт в
        # сокет, постоянно сбрасывается фоновым потоком (лог пишет и сам QEMU).
        def drain(sock):
            try:
                while True:
                    if not sock.recv(65536):
                        break
            except OSError:
                pass
        threading.Thread(target=drain, args=(s,), daemon=True).start()
        self.sock = s

    def text(self):
        try:
            data = self.log_path.read_bytes()
        except FileNotFoundError:
            return ""
        return data.decode("latin-1").replace("\r", "")

    def wait_for(self, pattern, timeout=60.0, start=0):
        """Ждать строку, соответствующую `pattern`, начиная с `start`."""
        rx = re.compile(pattern, re.M)
        deadline = time.time() + timeout
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise AssertionError(
                    f"QEMU завершился (код {self.proc.returncode}) до '{pattern}':\n"
                    + self.proc.stderr.read().decode(errors="replace"))
            m = rx.search(self.text(), start)
            if m:
                return m.end()
            time.sleep(0.1)
        raise AssertionError(f"таймаут {timeout}s: не дождались '{pattern}'")

    def send(self, data):
        first = self.sock is None
        self._connect()
        if first:
            # Первый байт сразу после connect() QEMU теряет на serial-сокете
            # (наблюдалось как «sensor: 4 bytes received» для 5 посланных).
            time.sleep(1.0)
        self.sock.sendall(data)

    def send_key(self, key):
        """Нажать клавишу через монитор QEMU (HMP sendkey)."""
        m = socket.socket(socket.AF_UNIX)
        m.connect(str(self.monitor_path))
        time.sleep(0.3)
        m.recv(65536)
        m.sendall(f"sendkey {key}\n".encode())
        time.sleep(0.3)
        m.close()

    def close(self):
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGKILL)
            self.proc.wait()
        if self.sock:
            self.sock.close()


class Checks:
    def __init__(self):
        self.failed = 0
        self.passed = 0

    def ok(self, name):
        self.passed += 1
        print(f"  PASS  {name}")

    def fail(self, name, why):
        self.failed += 1
        print(f"  FAIL  {name}: {why}")

    def cond(self, name, condition, why):
        if condition:
            self.ok(name)
        else:
            self.fail(name, why)

    def that(self, name, fn):
        try:
            fn()
        except AssertionError as e:
            self.fail(name, str(e).strip())
        else:
            self.ok(name)


def scenario_smoke(guest, checks):
    """Базовый контур: handoff, обучение, вытеснение, COM1, диск, отсутствие аварий."""
    t = guest
    checks.that("handoff: свои таблицы страниц (UEFI или BIOS-загрузчик)",
                lambda: t.wait_for(r"(on own page tables|own paging active, no firmware)"))
    # Низкий уровень фиксирован стендом (ответ на «хрупкость среды»): сегменты
    # CS=0x8/SS=0x10 — селекторы СВОЕЙ GDT, загруженной ядром до контура.
    checks.that("своя GDT загружена: CS=0x8 SS=0x10 (селекторы своего GDT)",
                lambda: t.wait_for(r"APIC_BASE = 0x[0-9a-f]+ \(EXTD=\w+\), CS=0x8 SS=0x10"))
    checks.that("прерывания и таймер включены", lambda: t.wait_for(r"LAPIC timer active"))
    t.wait_for(r"Learning test complete\. Synapse weights: stem->thalamus=\d+, thalamus->cortex=\d+")
    w = re.search(r"stem->thalamus=(\d+), thalamus->cortex=(\d+)", t.text())
    a, b = int(w.group(1)), int(w.group(2))
    checks.cond("обучение фазы 1: веса выросли", a > 1 and b > 1, f"веса {a},{b}")
    checks.that("фаза 2 (чистое вытеснение) завершена", lambda: t.wait_for(r"Preemption test complete"))
    end = t.wait_for(r"Plasticity Test Finished")
    checks.that("диск читается без ошибок",
                lambda: t.wait_for(r"disk: (\d+) sectors read, 0 errors", start=end))

    # COM1: байты извне проходят контур «орган чувств → Таламус → Кора».
    t.send(b"HELLO")
    checks.that("COM1: принято 5 байт",
                lambda: t.wait_for(r"sensor: 5 bytes received, 0 overruns", start=end, timeout=30))
    # Этап IX/X: путь COM1 — врождённая дуга (эффективность 1000): STDP (импульс
    # → спайк Коры) и дофамин после успехов держат её на пределе.
    checks.that("COM1: путь на пределе эффективности (com1=[1000,1000])",
                lambda: t.wait_for(r"com1=\[1000,1000\]", start=end, timeout=30))
    # Нейрон «интегрируй-и-срабатывай»: сильный синапс доводит Кору до порога
    # (800), и она срабатывает от одного импульса.
    checks.that("Кора сработала от одного импульса по сильному синапсу (neuron 2: fired, via ThalamusToCortexCom1)",
                lambda: t.wait_for(r"neuron 2: fired #\d+ \(p=\d+ >= 800, via ThalamusToCortexCom1\)", start=end, timeout=30))
    # Слабый («наивный», 400) путь органа чувств сам Кору не будит — импульс
    # подпороговый (внимание как свойство сети).
    checks.that("слабый путь не будит Кору: подпороговый импульс: neuron 2: subthreshold (p < 800)",
                lambda: t.wait_for(r"neuron 2: subthreshold \(p=\d+ < 800", timeout=30))

    log = t.text()
    checks.cond("нет паники", "PANIC" not in log, "PANIC в логе")
    boots = len(re.findall(r"Kernel successfully awake", log))
    checks.cond("нет перезагрузок ядра", boots == 1,
                f"ядро стартовало {boots} раз — был сброс (Triple Fault?)")
    checks.cond("нет исключений в нейронах", "Emergency:" not in log, "сработал emergency_handler")


def scenario_ring3(guest, checks):
    """Кора в Ring 3: CPL, syscall через синапсы, изоляция страницами, энергия."""
    t = guest
    checks.that("программы Ring 3 стартовали (нейроны 7 и 8, кадры из распределителя)",
                lambda: t.wait_for(r"User program \(Ring 3\): neuron 7"))
    checks.that("вторая программа Ring 3 стартовала в своём окне",
                lambda: t.wait_for(r"User program \(Ring 3\): neuron 8"))
    checks.that("обе программы исполняются в Ring 3 (CPL=3), каждая знает свой номер",
                lambda: t.wait_for(r"user cortex 7: awake, CPL=3"))
    checks.that("программа 8 тоже печатает CPL=3",
                lambda: t.wait_for(r"user cortex 8: awake, CPL=3"))
    boot = len(t.text())

    # Полный путь «сенсор → Таламус → Кора → Кора(Ring 3) → Ствол → ответ».
    t.send(b"A")
    m = t.wait_for(r"user cortex: stem read sector, status=(\d+), mbr signature (\w+)", start=boot)
    line = t.text()[boot:m]
    checks.cond("запрос Ring 3 исполнен Стволом: сектор 0, сигнатура MBR",
                "status=0, mbr signature ok" in line, line.strip()[-60:])
    t.wait_for(r"user=\[\d+,(\d+),(\d+)\]", start=boot)
    w = re.findall(r"user=\[(\d+),(\d+),(\d+)\]", t.text()[boot:])
    checks.cond("пути Коры Ring 3 обучаются (запрос и ответ укрепились)",
                int(w[-1][1]) >= 2 and int(w[-1][2]) >= 3, f"user={w[-1]}")

    # Изоляция: чтение памяти ядра из Ring 3 → #PF → рефлекс перезапускает
    # нейрон 7, ядро продолжает работать.
    before = len(t.text())
    t.send(b"X")
    checks.that("Ring 3: чтение адреса ядра дало #PF (err=5: страница есть, доступ из Ring 3 запрещён)",
                lambda: t.wait_for(r"Emergency: exception #14 \(page fault\) cr2=1000 pte=\w+ rip=4000\w+ err=5\b", start=before, timeout=30))
    checks.that("рефлекс: нейрон 7 (Ring 3) перезапущен, а не система",
                lambda: t.wait_for(r"-> neuron 7 \(Ring 3\) restarted", start=before))
    after = len(t.text())
    t.send(b"A")
    checks.that("после сбоя Кора Ring 3 снова работает: сектор прочитан",
                lambda: t.wait_for(r"stem read sector, status=0, mbr signature ok", start=after, timeout=30))
    checks.cond("изоляция не нарушена (чтение ядра не вернуло данные)",
                "ISOLATION BROKEN" not in t.text(), "user-код прочитал память ядра")

    # Лимбическая оценка: серия запросов упирается в бюджет энергии,
    # затем энергия восстанавливается и запросы снова проходят.
    before = len(t.text())
    t.send(b"B")
    t.wait_for(r"burst ok=(\d+) ref=(\d+)", start=before, timeout=30)
    ok, refused = re.search(r"burst ok=(\d+) ref=(\d+)", t.text()[before:]).groups()
    checks.cond("энергия: часть серии отклонена, часть исполнена",
                int(ok) >= 1 and int(refused) >= 1, f"ok={ok} refused={refused}")
    time.sleep(1.0)
    after = len(t.text())
    t.send(b"A")
    checks.that("энергия восстановилась: следующий запрос исполнен",
                lambda: t.wait_for(r"stem read sector, status=0, mbr signature ok", start=after, timeout=30))

    # NX: код со стека (страница без права исполнения) не исполняется.
    before = len(t.text())
    t.send(b"N")
    checks.that("NX: переход на код стека дал #PF с битом выборки (err=15)",
                lambda: t.wait_for(r"Emergency: exception #14 \(page fault\) cr2=4000\w+ pte=\w+ rip=4000\w+ err=1[0-9A-F] ", start=before, timeout=30))
    after = len(t.text())
    t.send(b"A")
    checks.that("после NX-сбоя Кора Ring 3 снова работает",
                lambda: t.wait_for(r"stem read sector, status=0, mbr signature ok", start=after, timeout=30))
    checks.cond("NX соблюдён (код стека не исполнялся)", "NX NOT ENFORCED" not in t.text(), "код со стека исполнился")

    log = t.text()
    boots = len(re.findall(r"Kernel successfully awake", log))
    checks.cond("нет перезагрузок ядра", boots == 1, f"ядро стартовало {boots} раз")
    checks.cond("нет паники", "PANIC" not in log, "PANIC в логе")


def scenario_memory(workdir, checks, boot_mode="uefi"):
    """Память мозга: обучение сохраняется при «сне» и переживает перезагрузку."""
    Path(workdir).mkdir(parents=True, exist_ok=True)
    brain = Path(workdir) / "brain.img"
    # Диск памяти: raw-образ 1 МиБ (primary slave).
    with brain.open("wb") as f:
        f.truncate(1024 * 1024)

    # Прогон 1: чистый мозг, обучение по COM1, затем команда сна.
    g1 = Guest(KERNEL_ELF, Path(workdir) / "run1", brain_img=brain,
               boot_mode=boot_mode)
    try:
        t = g1
        checks.that("прогон 1: диск памяти пуст — свежий мозг",
                    lambda: t.wait_for(r"memory: fresh brain \(no saved state\)"))
        end = t.wait_for(r"Plasticity Test Finished")
        t.send(b"HELLO")
        # Ждём, пока обе программы отреагируют на все 5 байт (10 успешных
        # запросов): тогда конкуренция ослабит путь клавиатуры→Кора до ≈150.
        t.wait_for(r"thalamic routing: .*kbd=\[400,1[0-5]\d\]", start=end, timeout=60)
        t.send(b"S")
        checks.that("прогон 1: «сон» — консолидация и сохранение на диск памяти",
                    lambda: t.wait_for(r"sleep: consolidated \d+ recent paths, decayed \d+ paths, memory saved \(\d+ paths\), sleep pressure \d+ -> 0", start=end))
    finally:
        g1.close()
    saved = brain.read_bytes()
    checks.cond("образ диска памяти содержит заголовок PMOSBRAIN",
                saved[:9] == b"PMOSBRAIN", f"первые байты {saved[:16]!r}")
    # Эффективности — по 8 байт на путь (вес, счётчик), путь i на offset 8*i сектора 1.
    def eff(path):
        return int.from_bytes(saved[512 + 8 * path:512 + 4 + 8 * path], "little")
    # com1→таламус — путь №2: врождённая дуга, после HELLO и 'S' на пределе.
    checks.cond("на диске эффективность com1→таламус = 1000 (врождённая дуга, использована)",
                eff(2) == 1000, f"на диске {eff(2)}")
    # таламус→кора (клавиатура) — путь №5: 10 успешных запросов по COM1
    # (5 байт × 2 программы) ослабили его на 25 каждый: 400 − 250 = 150
    # (минус медленное забывание — не больше нескольких единиц).
    w_kbd = eff(5)
    checks.cond("на диске путь клавиатуры→Кора ослаблен конкуренцией (≈150, не свежие 400)",
                100 <= w_kbd <= 150, f"на диске {w_kbd}")

    # Прогон 2: то же ядро, тот же диск памяти — обучение продолжается.
    g2 = Guest(KERNEL_ELF, Path(workdir) / "run2", brain_img=brain,
               boot_mode=boot_mode)
    try:
        t = g2
        checks.that("прогон 2: состояние восстановлено при загрузке",
                    lambda: t.wait_for(r"memory: restored 15 paths from disk memory"))
        m = re.search(r"memory: restored 15 paths from disk memory \(([^)]*)\)", t.text())
        checks.cond("прогон 2: эффективность com1→таламус = 1000 восстановлена с диска",
                    m is not None and "com1=1000" in m.group(1), m.group(1) if m else "нет строки восстановления")
        # Сторона «таламус→кора» зависит от того, сколько ответов Ствола успело
        # прийти до сна (энергия), поэтому — не точное значение, а «не ниже 15».
        checks.that("прогон 2: до нового ввода com1=[1000,1000] (врождённая дуга восстановлена)",
                    lambda: t.wait_for(r"thalamic routing: com1=\[1000,1000\]"))
        # Путь клавиатуры→Кора восстановился ослабленным (≈150), а не свежим (400):
        # выученное состояние переживило перезагрузку.
        checks.that("прогон 2: ослабленный конкуренцией путь клавиатуры восстановлен (kbd=[..,1xx])",
                    lambda: t.wait_for(r"thalamic routing: .*kbd=\[\d+,1[0-5]\d\]"))
    finally:
        g2.close()


def scenario_learning(guest, checks):
    """Обучение с затуханием и конкуренцией путей."""
    t = guest
    t.wait_for(r"user cortex 8: awake, CPL=3")
    boot = len(t.text())
    # Три успешные «вспышки» по COM1 (две программы — 6 успехов). Путь COM1 —
    # врождённая дуга: Хебб и дофамин возвращают её на максимум (1000).
    t.send(b"AAA")
    checks.that("успех по COM1: путь на пределе эффективности com1=[1000,1000]",
                lambda: t.wait_for(r"thalamic routing: com1=\[1000,1000\]", start=boot, timeout=40))
    # Конкуренция: каждый успех по COM1 ослабляет «корковые» пути остальных
    # органов на 25: 400 − 6×25 = 250 (сторона «орган→Таламус» не меняется:
    # забывание возвращает к точке покоя, а не ниже).
    checks.that("конкуренция: путь клавиатуры→Кора ослаблен до 250 (kbd=[400,250])",
                lambda: t.wait_for(r"thalamic routing: .*kbd=\[400,250\]", start=boot))
    before = len(t.text())
    t.send(b"S")
    t.wait_for(r"sleep: consolidated \d+ recent paths, decayed (\d+) paths", start=before)
    n = int(re.search(r"sleep: consolidated \d+ recent paths, decayed (\d+) paths", t.text()[before:]).group(1))
    # Без ввода с клавиатуры и без кадров сети/хоста не использовались три
    # пары путей: kbd, net, host — по 25 каждый.
    checks.cond("сон: затухают 6 неиспользованных путей (клавиатура, сеть, host-Кора)", n == 6, f"затухло {n}")
    checks.that("сон: активные пути не затухают — com1=[1000,1000] (байт S прошёл по пути)",
                lambda: t.wait_for(r"com1=\[1000,1000\]", start=before))


def updated_program():
    """Образ программы Коры, собранной с меткой `updated` (WP-26).

    Собирается `tools/test.sh`; при одиночном запуске сценария — здесь.
    Ядро при этом не пересобирается: его встроенная копия — обычная программа.
    """
    variant = KERNEL_DIR / "build" / "cortex_user_updated.elf"
    if not variant.exists():
        env = dict(os.environ, PMOS_PROGRAM_TAG="updated")
        subprocess.run(["cargo", "build", "--release"], cwd=REPO / "user", env=env,
                       check=True, stdout=subprocess.DEVNULL)
        variant.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(REPO / "user" / "target" / "x86_64-unknown-none" /
                        "release" / "cortex_user", variant)
    return variant


def scenario_programs(workdir, checks):
    """WP-26: программы Ring 3 читаются с диска (магазин `PMOSPROG`).

    Ядро одно и то же; меняется только образ на диске. Прогон 1 — в магазине
    две программы, нейрон 8 исполняет variant с меткой `updated`, которого в
    ядре нет. Прогон 2 — запись магазина испорчена: ядро пропускает её и
    работает со встроенной копией.
    """
    sys.path.insert(0, str(REPO / "tools"))
    import mkdisk  # формат магазина — тот же, что пишет tools/mkdisk.py

    base = Path(workdir)
    base.mkdir(parents=True, exist_ok=True)
    built = (KERNEL_DIR / "build" / "disk.img").read_bytes()

    # Прогон 1: две программы в магазине, ядро не пересобиралось.
    disk = bytearray(built)
    mkdisk.write_store(disk, [
        ("cortex_user", (KERNEL_DIR / "user" / "cortex_user.elf").read_bytes()),
        ("cortex_updated", updated_program().read_bytes()),
    ])
    disk_path = base / "disk-two-programs.img"
    disk_path.write_bytes(disk)
    g1 = Guest(KERNEL_ELF, base / "run1", boot_mode="bios", disk_img=disk_path)
    try:
        t = g1
        checks.that("магазин программ прочитан с диска: 2 записи",
                    lambda: t.wait_for(r"programs: 2 from disk store \(LBA 2048\)", timeout=120))
        checks.that("таблица программ: [0] cortex_user, [1] cortex_updated",
                    lambda: t.wait_for(r"programs: \[1\] cortex_updated \d+ bytes"))
        checks.that("нейрон 7 исполняет программу 0 из магазина (awake)",
                    lambda: t.wait_for(r"user cortex 7: awake, CPL=3"))
        checks.that("нейрон 8 исполняет программу 1 (updated): образ с диска, ядро не пересобиралось",
                    lambda: t.wait_for(r"user cortex 8: updated, CPL=3"))
        boot = len(t.text())
        t.send(b"A")
        checks.that("системный вызов из Коры работает: сектор прочитан Стволом",
                    lambda: t.wait_for(r"stem read sector, status=0, mbr signature ok", start=boot, timeout=30))
        log = t.text()
        checks.cond("нет паники", "PANIC" not in log, "PANIC в логе")
        checks.cond("магазин не заменён резервом", "built-in copy" not in log,
                    "ядро ушло на встроенную копию")
    finally:
        g1.close()

    # Прогон 2: портим CRC единственной записи собранного диска.
    disk = bytearray(built)
    crc_off = mkdisk.PROGRAM_LBA * 512 + 16 + 44
    disk[crc_off] ^= 0xFF
    disk_path = base / "disk-damaged.img"
    disk_path.write_bytes(disk)
    g2 = Guest(KERNEL_ELF, base / "run2", boot_mode="bios", disk_img=disk_path)
    try:
        t = g2
        checks.that("испорченная запись пропущена (crc mismatch)",
                    lambda: t.wait_for(r"programs: entry 0 skipped \(crc mismatch\)", timeout=120))
        checks.that("целых записей нет — ядро берёт встроенную копию",
                    lambda: t.wait_for(r"programs: disk store unavailable \(all entries damaged\) - built-in copy"))
        checks.that("Кора работает и с повреждённым магазином: обе программы в Ring 3",
                    lambda: t.wait_for(r"user cortex 8: awake, CPL=3"))
        log = t.text()
        checks.cond("нет паники", "PANIC" not in log, "PANIC в логе")
    finally:
        g2.close()


TRIAL_RX = r"cortex trial (\d+): a=(\d) r=([+-])1 v=\[(-?\d+) (-?\d+) (-?\d+) (-?\d+)\]"
HABIT_RX = r"habit: organ=3 stim=0x74 action=3 arg=(\d+) (ok|FAILED) \(strength (\d+)\)"


def scenario_conditioning(workdir, checks):
    """Этап VIII «Обучение» (WP-27..29): поведение меняется от опыта.

    Мир Коры — секторы 1000..1003 системного диска; награду даёт сектор с
    меткой `PM`. Стимул `t` по COM1 — «проба»: Кора выбирает действие (PROBE
    сектора) и учится на исходе. Прогон 1 (награда в секторе 1002): Кора
    исследует действия, находит награду и повторяет её, пока связка
    «стимул → действие» не станет привычкой — дальше её исполняет Ствол, не
    будя Кору. «Сон» записывает и веса, и привычки на диск мозга. Прогон 2
    (тот же мозг, мир изменён — награда в секторе 1000): привычка больше не
    находит награду, слабеет и угасает; Кора вспоминает политику, видит
    провал старого действия, переучивается и выучивает новую привычку.
    """
    base = Path(workdir)
    base.mkdir(parents=True, exist_ok=True)
    built = (KERNEL_DIR / "build" / "disk.img").read_bytes()

    def world(good):
        """Образ системного диска с меткой `PM` в секторе 1000 + good."""
        disk = bytearray(built)
        if len(disk) < 1004 * 512:
            disk.extend(bytes(1004 * 512 - len(disk)))
        off = (1000 + good) * 512
        disk[off:off + 2] = b"PM"
        path = base / f"disk-good{good}.img"
        path.write_bytes(disk)
        return path

    brain = base / "brain.img"
    with brain.open("wb") as f:
        f.truncate(1024 * 1024)

    def probe(t):
        """Послать стимул `t` и дождаться строки опыта Коры или привычки."""
        start = len(t.text())
        t.send(b"t")
        return t.wait_for(f"({TRIAL_RX}|{HABIT_RX})", start=start, timeout=60)

    # ── Прогон 1: чистый мозг, награда в секторе 1002 ──────────────────────
    g1 = Guest(KERNEL_ELF, base / "run1", brain_img=brain, boot_mode="bios", disk_img=world(2))
    try:
        t = g1
        checks.that("прогон 1: на диске памяти нет привычек — свежий мозг",
                    lambda: t.wait_for(r"habits: none \(no saved habits\)", timeout=120))
        checks.that("Кора Ring 3 проснулась", lambda: t.wait_for(r"user cortex 7: awake, CPL=3"))
        # Пока привычки нет, каждый стимул уходит Коре: она исследует
        # действия по очереди, пока не найдёт награду, и повторяет его.
        start = len(t.text())
        for _ in range(8):
            probe(t)
        log = t.text()[start:]
        trials = re.findall(TRIAL_RX, log)
        got = [(int(a), r) for (_, a, r, *_v) in trials]
        want = [(0, "-"), (1, "-")] + [(2, "+")] * 6
        checks.cond("Кора исследовала действия и нашла награду: a=0 −, a=1 −, a=2 + (×6)",
                    got == want, f"последовательность опытов {got}, ожидалась {want}")
        v = [int(x) for x in trials[-1][3:]]
        checks.cond("ценность действия 2 выросла с опытом (v[2] > 0), действий 0 и 1 — отрицательна",
                    v[2] > 0 and v[0] < 0 and v[1] < 0, f"v={v}")
        checks.that("повторённая связка стала привычкой (базальные ганглии)",
                    lambda: t.wait_for(r"habit formed: organ=3 stim=0x74 action=3 arg=1002", start=start))
        # Привычка есть: стимул больше не будит Кору — Ствол исполняет сам.
        start = len(t.text())
        for _ in range(2):
            probe(t)
        log = t.text()[start:]
        habits = re.findall(HABIT_RX, log)
        checks.cond("привычка исполняется Стволом без Коры: arg=1002 ok, сила растёт (7, 8)",
                    habits == [("1002", "ok", "7"), ("1002", "ok", "8")], f"строки привычек {habits}")
        checks.cond("Кора не просыпалась на стимул (нет новых опытов)", "cortex trial" not in log,
                    "Кора провела опыт при сформированной привычке")
        # Сон — консолидация: привычки и политика уходят на диск мозга.
        before = len(t.text())
        t.send(b"S")
        checks.that("сон: веса синапсов сохранены",
                    lambda: t.wait_for(r"sleep: consolidated \d+ recent paths, decayed \d+ paths, memory saved \(\d+ paths\), sleep pressure \d+ -> 0", start=before, timeout=60))
        checks.that("сон: привычка сохранена на диск мозга",
                    lambda: t.wait_for(r"sleep: habits saved \(1\)", start=before))
        checks.cond("нет паники", "PANIC" not in t.text(), "PANIC в логе")
    finally:
        g1.close()

    # Что осталось на диске памяти после сна (первичные слейв-секторы).
    disk = brain.read_bytes()
    policy, habits_sector = disk[16 * 512:16 * 512 + 512], disk[2 * 512:3 * 512]
    checks.cond("диск памяти, сектор 16: политика Коры (PM, версия 1, 8 опытов)",
                policy[:3] == b"PM\x01" and int.from_bytes(policy[11:13], "little") == 8,
                f"заголовок {policy[:16]!r}")
    values = [int.from_bytes(policy[3 + 2 * i:5 + 2 * i], "little", signed=True) for i in range(4)]
    checks.cond("диск памяти: выученная ценность — действие 2 лучше остальных",
                values[2] == max(values) and values[2] > 0, f"ценности {values}")
    checks.cond("диск памяти, сектор 2: привычка (PMHAB, organ=3 stim=t → PROBE arg=1002, сила 8)",
                habits_sector[:5] == b"PMHAB" and habits_sector[5] == 1
                and habits_sector[16:19] == bytes([3, 0x74, 8])
                and int.from_bytes(habits_sector[20:24], "little") == 3
                and int.from_bytes(habits_sector[24:28], "little") == 1002,
                f"запись {habits_sector[:32]!r}")

    # ── Прогон 2: тот же мозг, мир изменён — награда в секторе 1000 ────────
    g2 = Guest(KERNEL_ELF, base / "run2", brain_img=brain, boot_mode="bios", disk_img=world(0))
    try:
        t = g2
        checks.that("прогон 2: привычка восстановлена с диска памяти",
                    lambda: t.wait_for(r"habits: restored 1 from disk memory", timeout=120))
        checks.that("прогон 2: веса синапсов восстановлены", lambda: t.wait_for(r"memory: restored \d+ paths"))
        checks.that("прогон 2: Кора Ring 3 проснулась", lambda: t.wait_for(r"user cortex 7: awake, CPL=3"))
        # Старая привычка срабатывает, но награды больше нет: слабеет и,
        # опустившись ниже порога, угасает — стимул снова уходит Коре.
        start = len(t.text())
        for _ in range(2):
            probe(t)
        log = t.text()[start:]
        habits = re.findall(HABIT_RX, log)
        checks.cond("привычка не находит награду: FAILED (6), FAILED (4)",
                    habits == [("1002", "FAILED", "6"), ("1002", "FAILED", "4")], f"строки привычек {habits}")
        checks.that("ослабшая привычка угасла — стимул снова уходит Коре",
                    lambda: t.wait_for(r"habit broken: organ=3 stim=0x74 action=3 arg=1002 - back to cortex", start=start))
        # Кора вспоминает политику: старое лучшее действие даёт неудачу,
        # она пробует другое и находит новую награду.
        formed = r"habit formed: organ=3 stim=0x74 action=3 arg=1000"
        for _ in range(8):
            probe(t)
            if re.search(formed, t.text()[start:]):
                break
        trials = re.findall(TRIAL_RX, t.text()[start:])
        got = [(int(a), r) for (_, a, r, *_v) in trials[:2]]
        checks.cond("Кора переучилась: старое действие a=2 — неудача, новое a=0 — награда",
                    got == [(2, "-"), (0, "+")], f"опыты {got}")
        checks.cond("новая связка тоже становится привычкой (arg=1000)", re.search(formed, t.text()[start:]) is not None,
                    "после 8 проб привычка не сформировалась: " + str([(a, r) for (_, a, r, *_v) in trials]))
        start = len(t.text())
        probe(t)
        checks.that("новая привычка исполняется Стволом: arg=1000 ok",
                    lambda: t.wait_for(r"habit: organ=3 stim=0x74 action=3 arg=1000 ok \(strength 7\)", start=start))
        checks.cond("нет паники", "PANIC" not in t.text(), "PANIC в логе")
    finally:
        g2.close()


def scenario_neuron(guest, checks):
    """Этап IX «Нейронное ядро»: мозг — не имена поверх планировщика.

    Проверяются свойства настоящей сети «интегрируй-и-срабатывай»:
    слабый синапс не будит Кору (подпороговый импульс), фоновое бодрствование
    суммируется с ним до спайка, активный путь укрепляется по Хеббу, награда
    даёт кредит всему недавнему пути (дофамин), угроза опускает пороги.
    """
    t = guest
    end = t.wait_for(r"Plasticity Test Finished")
    t.wait_for(r"user cortex 8: awake, CPL=3")

    # 1. Порог: наивный путь (400) сам Кору не будит — импульс подпороговый.
    checks.that("порог: слабый синапс не будит Кору — подпороговый импульс (p < 800)",
                lambda: t.wait_for(r"neuron 2: subthreshold \(p=\d+ < 800, via ThalamusToCortex\w+\)", start=end, timeout=60))
    # 2. Суммация: фоновое бодрствование (200 за пульс) складывается со слабым
    #    импульсом — Кора срабатывает, когда сумма достигает порога.
    checks.that("суммация: слабый импульс + фон дошли до порога — Кора сработала (>= 800)",
                lambda: t.wait_for(r"neuron 2: fired #\d+ \(p=\d+ >= 800, via ThalamusToCortex\w+\)", start=end, timeout=60))

    # 3. STDP: путь растёт, когда его импульсы ПРЕДСКАЗЫВАЮТ спайк Коры
    #    (импульс → срабатывание = LTP); награды для роста не нужно.
    boot = len(t.text())
    t.wait_for(r"thalamic routing: .*disk=\[(\d+),", start=boot, timeout=60)
    first = int(re.search(r"thalamic routing: .*disk=\[(\d+),", t.text()[boot:]).group(1))
    checks.that("STDP: причинный путь диска растёт до 900+ (импульс → спайк Коры, без награды)",
                lambda: t.wait_for(rf"thalamic routing: .*disk=\[(9\d\d|1000),", start=boot, timeout=180))
    checks.cond(f"STDP: рост зафиксирован ({first} → 900+)", first < 900, f"первое значение {first}")

    # 4. Дофамин: успех действия — кредит всем недавним путям, а не одному счётчику.
    before = len(t.text())
    t.send(b"A")
    checks.that("дофамин: успех вызвал выброс (+4, reward)",
                lambda: t.wait_for(r"limbic: dopamine \+4 \(reward\)", start=before, timeout=60))
    m = re.search(r"limbic: (\d+) recent paths credited", t.text()[before:])
    checks.cond("дофамин: кредит получили несколько путей сразу (весь путь: ≥ 3)",
                m is not None and int(m.group(1)) >= 3, f"строка кредита: {m.group(0) if m else 'нет'}")

    # 5. Страх: сбой нейрона (исключение из Ring 3) — норадреналин, пороги вдвое ниже;
    #    после этого слабый путь будит Кору при 400.
    before = len(t.text())
    t.send(b"X")
    checks.that("страх: исключение в нейроне вызвало норадреналин (пороги ×½)",
                lambda: t.wait_for(r"limbic: fear \(noradrenaline\) for 2048 ticks: thresholds halved", start=before, timeout=60))
    checks.that("страх: при опущенном пороге слабый путь будит Кору (>= 4xx)",
                lambda: t.wait_for(r"neuron 2: fired #\d+ \(p=\d+ >= 4\d\d, via ThalamusToCortex\w+\)", start=before, timeout=60))

    # 6. Гомеостаз: давление сна растёт со временем бодрствования и повышает
    #    порог Коры (усталый мозг меньше реагирует на слабое); сон сбрасывает его.
    before = len(t.text())
    t.send(b"S")
    checks.that("гомеостаз: сон сбросил давление сна (sleep pressure N -> 0)",
                lambda: t.wait_for(r"sleep: .*sleep pressure (\d+) -> 0", start=before, timeout=60))
    m = re.search(r"sleep pressure (\d+) -> 0", t.text()[before:])
    checks.cond("гомеостаз: к моменту сна давление было > 0 (мозг бодрствовал)",
                m is not None and int(m.group(1)) > 0, f"давление {m.group(1) if m else '?'}")
    t.wait_for(r"thalamic routing", start=before)
    checks.that("гомеостаз: после сна порог Коры снова ≈800 (neuron 2: fired … >= 80x)",
                lambda: t.wait_for(r"neuron 2: fired #\d+ \(p=\d+ >= 80\d, via ThalamusToCortex\w+\)", start=before, timeout=60))

    # 7. Потенциалы и спайки видны в статистике; паники и перезагрузок нет.
    m = re.search(r"vitals: .*p=\[(\d+), (\d+), (\d+), (\d+), (\d+), (\d+), (\d+), (\d+), (\d+)\]", t.text())
    checks.cond("потенциалы нейронов различаются (это не константные приоритеты)",
                m is not None and len(set(m.groups())) >= 3, f"vitals: {m.group(0)[:90] if m else 'нет p='}")
    log = t.text()
    checks.cond("нет паники", "PANIC" not in log, "PANIC в логе")
    boots = len(re.findall(r"Kernel successfully awake", log))
    checks.cond("нет перезагрузок ядра", boots == 1, f"ядро стартовало {boots} раз")


SCENARIOS = {
    "smoke": scenario_smoke,
    "learning": scenario_learning,
    "ring3": scenario_ring3,
    "memory": scenario_memory,
    "programs": scenario_programs,
    "conditioning": scenario_conditioning,
    "neuron": scenario_neuron,
}


KERNEL_ELF = str(KERNEL_DIR / "build" / "puremind_kernel.efi")  # сценарий memory запускает QEMU дважды


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--kernel", default=str(KERNEL_DIR / "build" / "puremind_kernel.efi"))
    ap.add_argument("--boot", choices=["uefi", "bios"], default="uefi",
                    help="uefi: прошивка OVMF; bios: собственный загрузчик (WP-25)")
    ap.add_argument("--scenario", choices=sorted(SCENARIOS), required=True)
    ap.add_argument("--workdir", default=None, help="каталог QEMU (по умолчанию — временный)")
    ap.add_argument("--keep", action="store_true", help="не удалять каталог прогона")
    args = ap.parse_args()

    workdir = Path(args.workdir) if args.workdir else Path(tempfile.mkdtemp(prefix="pmos-"))
    checks = Checks()
    guest = None
    print(f"[{args.scenario}] ядро: {args.kernel}\n        QEMU-каталог: {workdir}")
    try:
        if args.scenario == "memory":
            scenario_memory(workdir, checks, boot_mode=args.boot)
        elif args.scenario == "programs":
            if args.boot != "bios":
                raise SystemExit("сценарий programs — только с --boot bios: "
                                 "магазин программ лежит на системном диске")
            scenario_programs(workdir, checks)
        elif args.scenario == "conditioning":
            if args.boot != "bios":
                raise SystemExit("сценарий conditioning — только с --boot bios: "
                                 "мир Коры лежит на системном диске")
            scenario_conditioning(workdir, checks)
        else:
            guest = Guest(args.kernel, workdir, boot_mode=args.boot)
            SCENARIOS[args.scenario](guest, checks)
    except AssertionError as e:
        checks.fail("сценарий прерван", str(e).strip())
    finally:
        if guest:
            guest.close()
    log = workdir if args.scenario in ("memory", "programs", "conditioning") else workdir / "serial.log"
    print(f"\nИтог: {checks.passed} прошло, {checks.failed} провалено; лог: {log}")
    if not args.keep and checks.failed == 0 and not args.workdir:
        shutil.rmtree(workdir, ignore_errors=True)
    sys.exit(1 if checks.failed else 0)


if __name__ == "__main__":
    main()
