@echo off
setlocal
chcp 65001 >nul
cd /d "%~dp0"
title 多书源小说下载器
if not exist "tomato-novel-downloader.exe" (
    echo 缺少 tomato-novel-downloader.exe，请先编译或使用完整的程序目录。
    pause
    exit /b 1
)
if not exist "data" mkdir "data"
if not exist "books" mkdir "books"
set "TOMATO_WEB_ADDR=127.0.0.1:18423"
set "TOMATO_WEB_BASE_PATH="
if not defined TOMATO_SOURCE_FAKE_IP if exist "data\enable-fake-ip.flag" set "TOMATO_SOURCE_FAKE_IP=1"
cd /d "%~dp0books"
echo 多书源小说下载器正在启动。请保持此窗口开启，按 Ctrl+C 停止服务。
echo 如果浏览器没有自动打开，请访问 http://127.0.0.1:18423/#sources
echo 下载目录为 %CD%
if /i not "%~1"=="--no-browser" start "" /min powershell.exe -NoProfile -WindowStyle Hidden -Command "for($i=0; $i -lt 35; $i++){try{$s=Invoke-RestMethod -Uri 'http://127.0.0.1:18423/api/status' -TimeoutSec 2; if($s.version -like '*-sources.*'){Start-Process 'http://127.0.0.1:18423/#sources'; break}} catch {} Start-Sleep -Milliseconds 300}"
"..\tomato-novel-downloader.exe" --server --data-dir "..\data"
if errorlevel 1 (
    echo 启动失败。请查看提示或 data\logs，确认端口 18423 未被其他程序占用。
    pause
)
endlocal
