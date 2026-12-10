# Документация Python файлов Q3V-1D

> Актуальная архитектура (потоки, дедупликация, кэш) — см. [ARCHITECTURE.md](ARCHITECTURE.md).
> Ниже — краткий справочник по модулям.

## engines/download_cache.py

Потокобезопасный дедуплицирующий кэш загрузок (чистый stdlib, без Qt).
URL → `./cache/<sha256(url)[:16]>_<basename>` + `.meta.json`.

#### `ensure_asset(url, progress_cb=None, cancel_event=None, timeout=10, max_attempts=3, fresh=False) -> str`
- Один GET на URL при любом числе конкурентных запросов (per-URL lock)
- HEAD-ревалидация диска (ETag/Last-Modified/size), докачка в `.part`, атомарный replace
- Бросает `DownloadError` / `DownloadCancelled`

#### `fetch_text(url, timeout=10, ttl=120)`
Single-flight + TTL-кэш для мелких текстов (версии, modlist).

#### `asset_path(url)`, `invalidate(url)`, `reset()`
Путь в кэше; сброс одного URL; сброс только памяти (диск сохраняется).

## engines/task_manager.py

Qt-слой: `TaskManager(QObject)` с `QThreadPool`.
`submit(label, fn)` запускает `fn(progress_cb, cancel_event, log_cb)`;
сигналы `task_started/task_progress/task_finished(id, ok, error, result)/log_message/all_finished`;
`cancel(task_id)`, `cancel_all()`, `has_running(prefix)`.

## engines/base_methods.py

### Функции

#### `check_vulkan_support() -> bool`
Проверяет поддержку Vulkan на системе:
- Инициализирует VkInstance
- Перечисляет доступные GPU
- Возвращает True, если Vulkan работает

#### `check_url(url)`
Проверяет доступность URL:
- Возвращает True, если статус 200
- Возвращает False при ошибках

#### `caption()`
Выводит контактную информацию:
- Telegram автора
- GitHub репозиторий
- Благодарность

#### `furl(url)`
Заменяет части URL по конфигурации:
- Проходит по всем записям в `c_info.values`
- Заменяет `[OS]`, `[CBRANCH]`, `[RURL]`

#### `get_relative_paths(folder_path: str) -> list[str]`
Получает список относительных путей всех файлов в директории:
- Игнорирует скрытые файлы
- Возвращает пути в формате `/path/to/file`

#### `launch(args, args2='', force_ogl=False)`
Запускает Quake 3:
- Проверяет наличие engine.txt
- Определяет Vulkan и OpenGL движки
- Проверяет наличие Vulkan Loader
- Автоматически выбирает Vulkan (если доступен и force_ogl=False)
- Запускает процесс с аргументами
- Для Linux добавляет chmod +x

---

## engines/download_tools.py

### Функции

#### `downloader(file_url, file_path, file_name, skip=False, max_attempts=10)`
Скачивает файл с поддержкой докачки:
- **file_url** — URL для скачивания (поддерживает замену через furl)
- **file_path** — директория назначения
- **file_name** — имя файла
- **skip** — если True и файл существует, пропускает скачивание
- **max_attempts** — количество попыток при ошибках

**Особенности:**
- Поддержка Range Requests для частичной загрузки
- Автоматический прогресс-бар
- Проверка целостности по размеру
- Тайм-ауты и обработка исключений

#### `unziper(file_url, name, file_paths=[], skip=False, wanted_paths=None)`
Распаковывает архив:
- **file_url** — URL архива
- **name** — имя архива
- **file_paths** — список путей для распаковки
- **skip** — если True, пропускает скачивание
- **wanted_paths** — если задан, обрабатываются только нужные пути

**Особенности:**
- Использует cache для архивов
- Извлекает архив в temp_files
- Поддерживает фильтрацию по путям
- Возвращает список установленных файлов

#### `download(conf_file, skip=False, wanted_paths=None)`
Обработка конфигурации скачивания:
- **conf_file** — .dconf файл
- **skip** — если True, пропускает скачивание
- **wanted_paths** — фильтр по путям

**Формат .dconf:**
```
type;name;url;src;dest;...
```

- `type='a'` — архив (archive)
- `type='f'` — файл (file)

---

## engines/upd_tools.py

### Функции

#### `get_modlist()`
Загружает список модов из GitHub API:
- Скачивает index.json
- Возвращает JSON объект
- Возвращает False при ошибках

#### `autoupdate(skip=False)`
Автоматическое обновление всех модов:
- Получение списка модов и обновлений
- Сортировка по приоритету
- Последовательное обновление каждого мода
- Проверка приоритета после обновления

#### `get_git_hash(repo)`
Получает SHA-хэш последней версии:
- Запрос к GitHub API
- Возвращает None при ошибках

#### `get_version(repo_name)`
Получает версию мода:
- **version_type='url'** — скачивает с URL
- **version_type='git'** — получает git hash
- **version_type='version'** — использует статическую версию

#### `get_updates()`
Определяет моды, требующие обновления:
- Сравнивает текущую версию с новой
- Возвращает список имен модов

#### `update(repo_name, repare=False)`
Установка/обновление мода:
- Скачивает .dconf конфигурацию
- Распаковывает архивы
- Сохраняет манифест
- Восстанавливает более приоритетные моды
- Обновляет версию в bmod_conf

#### `_rm(repo_name)`
Удаление мода:
- Определение типа (high/low priority)
- Восстановление файлов низких приоритетов
- Удаление файлов мода
- Блокировка удаления файлов высоких приоритетов
- Legacy поддержка .dconf

#### `remove(repo_name)`
Обертка над `_rm`:
- Вызов `_rm(repo_name)`
- Сохранение состояния

---

## engines/bmods_tools.py

### Класс `bmod`

#### Инициализация
Загружает:
- Состояние модов из `{mod_branch}.bmod`
- Приоритеты из `tag_order.txt`
- Манифесты всех модов

#### `__getitem__(key)`
Получение версии мода по имени:
- Возвращает '0', если мода нет

#### `__setitem__(key, value)`
Установка версии мода:
- **value = (version, tag)**
- Если `version is None` — удаление тега
- Если `version is not None` — установка нового мода

#### `mod_list()`
Возвращает список имён установленных модов.

#### `save()`
Сохраняет состояние в файл `{mod_branch}.bmod`.

#### `_load_tag_order()`
Загрузка приоритетов тегов из `tag_order.txt`:
- Парсит секции `[branch]`
- Сохраняет порядок тегов в каждой ветке

#### `reload_tag_order()`
Перезагрузка приоритетов тегов.

#### `priority_of_tag(tag)`
Приоритет тега: `(branch, index)`
- Возвращает `(unregistered:tag, 0)` для неизвестных тегов

#### `priority_of(repo_name, modlist=None)`
Приоритет мода:
- Для установленного — из `mod_info`
- Для не установленного — из `modlist`
- Рaising KeyError, если невозможно определить

#### `_load_all_manifests()`
Загрузка манифестов всех модов из файла.

#### `_save_all_manifests()`
Сохранение всех манифестов в файл.

#### `has_manifest(repo_name)`
Проверка наличия манифеста мода.

#### `save_manifest(repo_name, files)`
Сохранение манифеста:
- **files** — плоский список путей

#### `load_manifest(repo_name)`
Получение списка файлов мода (плоский список).

#### `load_manifest_tree(repo_name)`
Получение дерева файлов мода (вложенный dict).

#### `delete_manifest(repo_name)`
Удаление манифеста:
- Удаляет из `_manifests`
- Обновляет файл `.bmod`

#### `build_ownership()`
Построение владения файлами:
- Возвращает `path -> (repo_name, priority)`
- Учитывает приоритеты тегов
- Предупреждает о конфликтах между ветками

#### `owner_of(path)`
Владелец конкретного файла.

#### `check_priority_sanity()`
Проверка логики приоритетов:
- Сравнивает размеры манифестов
- Предупреждает о возможной инверсии

---

## engines/gui_tools.py

### Классы

#### `ToastNotification`
Всплывающее уведомление:
- **LEVEL_COLORS** — цвета для уровней
- **_active_toasts** — стек активных уведомлений
- `_build_ui()` — построение внешнего вида
- `_install_effects()` — установка анимаций
- `_target_pos()` — целевая позиция
- `_animate_in()` — анимация появления
- `_animate_out()` — анимация исчезновения
- `_on_hidden()` — после завершения анимации
- `_reflow_remaining()` — перемещение остальных уведомлений
- `show_error()`, `show_warning()`, `show_info()`, `show_success()` — статические методы

#### `DragHandle`
Полоска для перетаскивания окна:
- `mousePressEvent()` — начало перетаскивания
- `mouseMoveEvent()` — движение окна
- `mouseReleaseEvent()` — завершение перетаскивания

#### `Terminal`
Терминал с перехватом stdout/stderr:
- `_text_written` — сигнал при записи текста
- `set_font()` — установка шрифта
- `scrollContentsBy()` — прокрутка
- `paintEvent()` — отрисовка фона
- `write()` — запись текста
- `flush()` — сброс буфера
- `restore()` — восстановление stdout/stderr
- `_append()` — добавление текста

#### `ModTableWidget`
Таблица модов:
- `mod_button_clicked` — сигнал
- `_setup_table()` — настройка таблицы
- `connect_window(window)` — подключение окна
- `add_mod_row()` — добавление строки
- `populate()` — заполнение таблицей
- `clear_mods()` — очистка таблицы
- `on_mod_button_clicked()` — обработка клика

#### `Ui_MainWindow`
Генерация UI:
- `setupUi()` — инициализация
- `_init_close_button_hover()` — настройка кнопки закрытия
- `_init_tabbar_hover()` — настройка панели вкладок
- `_check_close_hover()` — проверка наведения на кнопку закрытия
- `_check_tabbar_hover()` — проверка наведения на панель
- `retranslateUi()` — перевод UI
- `on_tab_changed()` — переключение вкладок
- `tab_hides()` — скрытие/показ панели

#### `MainWindow`
Главное окно:
- `_center_on_screen()` — центрирование
- `launch()` — запуск игры
- `qerror()` — вывод ошибки
- `open_terminal()` — открытие терминала
- `close_terminal()` — закрытие терминала
- `upd_status()` — обновление статусов
- `start_update()` — старт обновления

---

## engines/async_upd_tools.py

### Классы

#### `AutoUpdate`
Автоматическое обновление:
- **result_ready** — сигнал
- `run()` — выполнение

#### `Update`
Обновление мода:
- **repo_name** — имя мода
- **result_ready** — сигнал
- `run()` — выполнение

#### `Remove`
Удаление мода:
- **repo_name** — имя мода
- **result_ready** — сигнал
- `run()` — выполнение

---

## engines/demowrite.py

### Функции

#### Генерация конфигурации демов
Создает batchconvert.cfg для конвертации демо:
- Проходит по всем демофайлам (.dm_68)
- Создает шаги воспроизведения
- Сохраняет в out_cfg

---

## engines/flaunch.pyw

### Классы

#### `FDownload`
Первый этап загрузки:
- Создание директорий
- Скачивание base.dconf
- Автоматическое обновление

#### `MDownload`
Второй этап загрузки:
- Получение списка модов

---

## engines/launch.pyw

### Классы

#### `Get_Upd`
Проверка обновлений:
- **modlist_failed** — сигнал ошибки
- `run()` — выполнение
