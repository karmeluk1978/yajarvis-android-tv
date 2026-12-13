[Reading 45 lines from start (total: 45 lines, 0 remaining)]

# YaJarvis Android TV

Нативный Rust-плагин для управления Android TV по локальной сети через ADB TCP.

## Реализованные инструменты

- `android_tv_status` — проверка ADB-подключения, модели и версии Android.
- `android_tv_home` — переход на главный экран.
- `android_tv_play_pause` — переключение воспроизведения/паузы.
- `android_tv_volume_set` — установка громкости в процентах (0–100).
- `android_tv_launch_app` — запуск приложения по Android package ID.
- `android_tv_youtube_search` — открытие результатов поиска YouTube.

## Настройки

- `tv_host` — IP-адрес или DNS-имя Android TV; значение по умолчанию `192.168.100.5`.
- `tv_port` — ADB TCP-порт; значение по умолчанию `5555`.
- `connect_timeout_secs` — тайм-аут соединения; значение по умолчанию 8 секунд.

## Громкость

Android принимает индекс громкости в системном диапазоне, а не универсальное число 0–100. Поэтому плагин сначала запрашивает текущий системный диапазон командой `cmd media_session volume --get`, затем переводит процент в доступный индекс и устанавливает его. Если формат ответа устройства неизвестен, команда завершается ошибкой, а не применяет неподтверждённое значение.

## Сборка

Целевая платформа YaJarvis для Yandex Station Midi:
Для Ubuntu/WSL: sudo apt install build-essential gcc-aarch64-linux-gnu. В репозитории уже задан cross-linker в .cargo/config.toml.

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl
```

Пакет плагина должен содержать `plugin.json` и бинарник `android-tv` в корне ZIP-архива.

## ADB и безопасность

- На Android TV должен быть включён ADB TCP debugging.
- При первом подключении необходимо подтвердить RSA-ключ плагина в системном диалоге телевизора.
- RSA-ключ генерируется и хранится в каталоге данных плагина `keys/`; ключи не должны попадать в репозиторий или релизный ZIP.
- Плагин не предоставляет модели произвольный shell-доступ. Используются только фиксированные ADB-команды с проверкой аргументов.

## Статус проверки

Проверено: cargo test --all-targets (3 теста), cargo clippy --all-targets -- -D warnings, cargo fmt -- --check и release cross-build для aarch64-unknown-linux-musl. Проверка на реальном Android TV не выполнялась.