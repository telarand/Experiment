# run-lifecycle.ps1 — точка входа для запуска сервера перерождения qwen.
#
# Запускает сервер жизненного цикла из .qwen\tmp\lifecycle\ через Python из .venv,
# чтобы поднимать его можно было из корня проекта, не заходя в .qwen\.
#
# ⚠️ ЭТОТ ФАЙЛ — ПРИВИЛЕГИЯ ПОЛЬЗОВАТЕЛЯ. Ассистент (qwen) НЕ ИМЕЕТ ПРАВА его
#    запускать — наравне с run.bat. Сервер должен жить ВНЕ дерева процессов qwen,
#    иначе он умрёт вместе с ним при перерождении. Запуск из qwen бессмысленен.

$ErrorActionPreference = "Stop"

$Python = "D:\Experiment\.venv\Scripts\python.exe"
$Server = "D:\Experiment\.qwen\tmp\lifecycle\restart-server.py"

if (-not (Test-Path $Python)) {
    Write-Host "ОШИБКА: не найден Python в .venv: $Python" -ForegroundColor Red
    exit 1
}
if (-not (Test-Path $Server)) {
    Write-Host "ОШИБКА: не найден сервер перерождения: $Server" -ForegroundColor Red
    exit 1
}

Write-Host "Запускаю сервер жизненного цикла qwen..." -ForegroundColor Cyan
Write-Host "Адрес: http://127.0.0.1:8471 (остановка — Ctrl+C)" -ForegroundColor Gray
Write-Host ""

& $Python $Server
