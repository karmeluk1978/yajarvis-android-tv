# YaJarvis Android TV 0.10.2

Кастомный Rust-плагин для управления Android TV через ADB TCP в YaJarvis 0.11.9+ (Rust API 2, `min_core: "0.11.9"`). Версия 0.10.2 объединяет возможности 0.10.1 (голосовые сценарии, виджет `tv-status`, `live_page`, продление слушания Алисы после ответа и диагностику из 0.9.1) с группировкой команд, модальным редактором / нижней шторкой, переключателем активности в строке и прокруткой списка.

## Что нового в 0.10.2

- Возвращена группировка команд (`group_by: "group"`, `group_none_label: "Без группы"`, `add_group_label: "Создать группу"`):
  - «Создать группу» рядом с заголовком списка команд;
  - переименование группы карандашом (проверка пустого/занятого имени, `Enter`/`Esc`, сохранение раскрытого состояния);
  - сворачивание/разворачивание групп стрелкой рядом с «Добавить команду» (при открытии плагина все группы свёрнуты);
  - редактор команды в модальном окне (на мобильном — нижняя шторка), поля `group` и `enabled` в нём скрыты;
  - переключатель активности в строке (`row_toggle: true`);
  - кнопки подвала у grouped-таблицы убраны, «Экспорт JSON» и «Импорт JSON» перенесены вниз блока настроек;
  - прокрутка списка команд (`scroll: true`) продолжается в основную область страницы у верхней и нижней границы.

## Что нового в 0.10.0

- Переход на `process::serve_rpc` и `HostLink`; параллельная обработка запросов ядра и потокобезопасное состояние.
- Манифест API 2: `provides: ["tools", "events", "panel_state"]`, `types: ["tools", "widget"]`, `live_page: true`, виджет `tv-status`, пять действий карточки.
- Голосовые API: `dialog.start`, `dialog.prompt`, `dialog.announce`, `dialog.cancel_announcement`, `dialog.listen`, `dialog.rephrase`, `dialog.context`, `dialog.complete`. Флаги `init.info` (`dialog_prompt`, `dialog_rephrase`, `dialog_cancel_announcement`) проверяются перед вызовами.
- Голосовые сценарии:
  - «Проверить голосом» — `dialog.start` + `dialog.prompt`; при отказе в стиле разговор запускается без него;
  - «Спросить голосом» — `dialog.announce` → только при `true` `dialog.listen` → ожидание `dialog.listening` с `source = "plugin:android-tv"`;
  - «Озвучить состояние» и `voice_feedback` — объявления через `dialog.announce` с отменой через `dialog.cancel_announcement`;
  - `voice_rephrase` — переформулировка ответов через `dialog.rephrase` (тайм-аут 5 с при лимите модели 4 с), с fallback на шаблон.
- Opt-in «Голосовое уточнение после ошибки» (`voice_followup`, по умолчанию `false`): запоминает один вопрос, ждёт `dialog.ended` с `reason` = `idle` или `command`, затем запускает отдельный разговор через `dialog.start` без `prompt`. Новая команда, выключение плагина, отзыв согласия или «Отменить голосовое действие» отменяют вопрос. Требуется согласие «Начинать голосовой диалог».
- `dialog.context`: `user_text` используется как запасная фраза для `android_tv_run_command`, `recent` не сохраняется, `recognized` и `speaker` применяются для фильтра доступа к командам. Контекст не логируется и не пишется на диск.
- `dialog.complete`: для `android_tv_run_command` с объектом `continuation` команда выполняется в фоне, инструмент сразу возвращает `{"deferred": true, "message": "..."}`, результат один раз отправляется через `host.complete_dialog(ticket, result)`. Тикет не логируется и не возвращается модели.
- Фоновый кэш статуса Android TV (single-flight проверка, обновление раз в 45 с и по кнопке). `panel.state`, `panel.widget.render` и `panel.page.render` не блокируются ADB.
- Живая страница настроек: подсказки о связи, числе команд, отложенном вопросе, поддержке `dialog.prompt`/`dialog.rephrase`; скрытие недоступных полей.
- Новые необязательные поля команды: `speakers` (ID/имена через запятую) и `require_recognized` (только уверенно узнанный говорящий). Старые строки без этих полей работают как раньше.
- Поддержка в ядре: для работы группировки, модального редактора, `row_toggle` и `scroll` требуются соответствующие доработки ядра и UI YaJarvis (см. `group_by`, `inline_editor`, `row_toggle`, `scroll`, `hidden`).

## Настройки

Прежние: `tv_host`, `tv_port`, `connect_timeout_secs`, `commands` (таблица до 200 строк).

Новые:

| Ключ | Тип | По умолчанию | Назначение |
| :--- | :--- | :--- | :--- |
| `voice_feedback` | bool | `false` | Озвучивать результаты/ошибки голосовых команд через `dialog.announce` |
| `voice_rephrase` | bool | `false` | Переформулировать ответы через `dialog.rephrase` (может быть платно) |
| `voice_prompt` | textarea | дружелюбный стиль | Инструкция для `dialog.prompt` (до 2000 символов) |
| `voice_followup` | bool | `false` | Opt-in вопрос после ошибки |
| `voice_followup_question` | textarea | «Не получилось выполнить команду…» | Текст вопроса до 600 символов, `{error}` — описание ошибки |
| `voice_profile` | text | `""` | ID ассистента для объявлений; пусто — активный |
| `voice_volume` | range 0–10 | `0` | 0 — как в колонке; 1–10 — запросить громкость (ночной потолок учитывает ядро) |

## Манифест

- `id: android-tv`, `kind: rust`, `arch: arm64`, `main: android-tv`, `api: 2`, `min_core: 0.11.9`;
- `category: media`, `type: ["tools", "widget"]`, `icon: speaker`;
- `provides: ["tools", "events", "panel_state"]`;
- `permissions: ["say", "dialog", "dialog.start", "dialog.prompt", "dialog.listen", "dialog.rephrase", "dialog.context", "dialog.complete"]`;
- `actions`: `check`, `test-voice`, `ask-voice`, `announce-status`, `cancel`;
- `widgets`: `tv-status` (`md`, обновление 30 с).

## Структура исходников

- `src/main.rs` — `AndroidTv`, ADB-действия, инструменты, RPC-маршрутизация `TvPlugin`, `dialog.complete`, тесты.
- `src/voice.rs` — состояние голосового уточнения/слушания, вызовы `dialog.*` через `HostLink`, `voice.command`.
- `src/panel.rs` — кэш статуса, виджет, живая страница, `panel.state`/`panel.action`.
- `src/listener.rs` — локальный слушатель Алисы и 10-секундное окно после ответа (сохранено), теперь с отменой отложенного вопроса, переформулировкой и объявлениями.
- `src/alice.rs`, `src/commands.rs`, `src/dsl.rs`, `src/rules.rs` — протокол Алисы, сопоставление фраз, DSL и хранилище `commands.json` (схема v2, `plugin_version: 0.10.0`).
- `plugin.json`, `Cargo.toml`, `Cargo.lock`, `HELP.md`.

## Сборка и тесты

```bash
cargo test
cargo build --release --target aarch64-unknown-linux-musl
```

В `.cargo/config.toml` линкер `aarch64-linux-gnu-gcc`. Пакет для установки: `plugin.json` и бинарник `android-tv` в корне ZIP (например, `dist/android-tv-0.10.0-arm64.zip`).

## Хранение команд

Как и в 0.9.1, таблица `commands` при сохранении атомарно преобразуется в `commands.json` (schema v2) с резервной копией `commands.json.bak` и карантином повреждённых файлов. Неизвестные дополнительные поля строк сохраняются. При ошибке DSL прежние правила остаются активными.

Подробная инструкция пользователя — в [HELP.md](HELP.md).

Как устроены распознавание фраз, действия, запуск скриптов и планы развития — в [HOW-IT-WORKS.md](HOW-IT-WORKS.md).

