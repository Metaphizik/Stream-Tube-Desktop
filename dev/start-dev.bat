@echo off
rem dev-копия Stream Tube: своя папка данных, своя иконка, не мешает рабочей версии
setlocal
set "DEV_EXE=%~dp0streamtube-dev.exe"
set "STREAMTUBE_DATA_DIR=%LOCALAPPDATA%\StreamTubeDev"
set "PROD_DIR=%APPDATA%\StreamTube"

rem при первом запуске берём настройки рабочей версии (там прописан прокси)
if not exist "%STREAMTUBE_DATA_DIR%\settings.json" (
    if exist "%PROD_DIR%\settings.json" (
        if not exist "%STREAMTUBE_DATA_DIR%" mkdir "%STREAMTUBE_DATA_DIR%"
        copy /y "%PROD_DIR%\settings.json" "%STREAMTUBE_DATA_DIR%\settings.json" >nul
    )
)

start "" "%DEV_EXE%"
endlocal
