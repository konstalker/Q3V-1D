# Q3V-1D — Управление модами для Quake 3 (Rust)

## Обзор проекта

Графический лаунчер для Quake 3. Приложение позволяет:

- Устанавливать и удалять моды
- Автоматически обновлять моды
- Запускать игру с выбранными модами
- Просматривать список доступных модов

Лаунчер полностью переписан на Rust (ранее — Python + PyQt6).
Форматы файлов состояния (`.bmod`, `.tree`, `.dconf`, `branch.txt`),
раскладка каталогов и логика установки/удаления модов сохранены:
существующие установки продолжают работать без миграции.

Подробно об архитектуре — см. [ARCHITECTURE.md](ARCHITECTURE.md).

## Сборка и запуск

Требуется Rust (https://rustup.rs). GUI собирается с фичей `gui`
(egui/eframe, backend glow/OpenGL), проверка Vulkan — с фичей
`vulkan` (ash, загрузчик подгружается в рантайме — Vulkan SDK для
сборки не нужен).

```bash
cargo build --release          # бинарь: target/release/q3v1d-launcher
./engines/launch.sh            # обычный запуск (соберёт бинарь при необходимости)
./engines/launch.sh upd        # запуск + автообновление в терминале
./first_launch_lin.sh          # первый запуск: сборка, base-файлы, моды, ярлык на рабочем столе
```

Windows: `engines\launch.bat`, `first_launch_win.bat` — аналогично.

### Режимы командной строки

| Команда | Что делает |
|---|---|
| `q3v1d-launcher` | GUI: фоновая проверка обновлений, затем кнопка Launch/Update |
| `q3v1d-launcher upd` | GUI + автообновление в терминале |
| `q3v1d-launcher first-launch` | GUI: первый запуск (base.dconf + автообновление) |
| `q3v1d-launcher demowrite` | Сгенерировать `batchconvert.cfg` из демок и запустить игру |
| `q3v1d-launcher download <file.dconf> [skip]` | Установить .dconf без GUI |
| `q3v1d-launcher update <mod>` | Установить/обновить один мод без GUI |
| `q3v1d-launcher check` | Список модов, требующих обновления |

## Структура проекта

```
Q3V-1D/
├── Cargo.toml / Cargo.lock
├── src/
│   ├── main.rs            # Точка входа, режимы CLI/GUI
│   ├── lib.rs
│   ├── config.rs          # branch.txt (C_INFO/furl), пути, отмена/прогресс, параллельный запуск
│   ├── bmod.rs            # Состояние модов (.bmod/.tree), приоритеты, владение файлами
│   ├── download_cache.rs  # Дедуплицирующий кэш загрузок (single-flight, HEAD-ревалидация)
│   ├── download_tools.rs  # Скачивание и распаковка по .dconf (параллельно, zip-slip защита)
│   ├── upd.rs             # Сервисный слой: modlist, версии, установка/удаление/автообновление
│   ├── launch_game.rs     # Запуск игры (engine.txt), проверка Vulkan, check_url
│   ├── task.rs            # Фоновые задачи: пул потоков + канал событий для GUI
│   ├── gui.rs             # Графический интерфейс (egui): вкладки, таблица модов, терминал, тосты
│   └── demowrite.rs       # Генератор batchconvert.cfg для конвертации демо
├── tests/                 # Офлайн-тесты (локальный HTTP-сервер на stdlib)
│   ├── common/mod.rs
│   ├── download_cache.rs
│   ├── download_tools.rs
│   ├── bmod_store.rs
│   └── upd_offline.rs
├── engines/               # Рабочие данные лаунчера (CWD не обязан быть engines/)
│   ├── launch.sh / launch.bat
│   ├── mod_tree/          # branch.txt, {mod_branch}.bmod, {mod_branch}.tree
│   ├── download_confs/    # .dconf файлы (base.dconf и скачанные)
│   ├── cache/             # Кэш загрузок (<sha256(url)[:16]>_<basename> + .meta.json)
│   ├── temp_files/        # Временные файлы (modlist.json-зеркало и т.п.)
│   ├── icons/             # b3.png/.ico, back.png, tback.png
│   └── ui/                # Шрифты (ShareTech, FiraCode), style.css (справочно)
├── baseq3/                # Базовая папка игры
├── first_launch_lin.sh / first_launch_win.bat
├── version / sversion     # Версии сборки (@ / $ в .bmod)
└── ARCHITECTURE.md
```

## Ключевые форматы данных (без изменений относительно Python-версии)

### `engines/mod_tree/branch.txt`

```
основная_ветка
mod_ветка
https://repo.url/
linux
```

Строки: compilation_branch, mod_branch, repo_url, s_data (ОС).
В URL подставляются `[OS]`, `[CBRANCH]`, `[RURL]`.

### `engines/mod_tree/{mod_branch}.bmod`

```
tag1;name1|version1
tag2;name2|version2
```

`@` = содержимое `../version`, `$` = `../sversion` (подставляются при загрузке).
Один тег — один активный мод.

### `engines/mod_tree/{mod_branch}.tree`

Одно tab-отступное дерево для всех модов (верхний уровень — имя мода),
плоский список файлов, которые мод реально положил на диск.

### Приоритет модов

Ручного порядка больше нет: приоритет выводится из размера манифеста —
**чем больше файлов, тем ниже приоритет** (большие сборки — база),
чем меньше — тем выше (фокусированные моды перекрывают файлы больших).
Ключ: `(-file_count, name)`.

### `.dconf`

```
f;<name>;<url>;<dest_dir>
a;<archive_name>;<url>;<src_in_zip>;<dest_dir>;<src2>;<dest2>;...
```

## Тесты

Офлайн-тесты (сеть замокана локальным HTTP-сервером, GUI не нужен):

```bash
cargo test                          # всё, включая GUI-модуль
cargo test --no-default-features    # только сервисный слой (без egui/ash)
```

## Контакты

Telegram: https://telegram.me/konstalker

GitHub Issues: https://github.com/konstalker/Q3V-1D/issues
