# Q3V-1D — Управление модами для Quake 3

## Обзор проекта

Это графическая оболочка (GUI) для управления модами игры Quake 3. Приложение позволяет:
- Устанавливать и удалять моды
- Автоматически обновлять моды
- Запускать игру с выбранными модами
- Просматривать список доступных модов

## Структура проекта

```
Q3V-1D/
├── engines/                    # Движок приложения
│   ├── base_methods.py         # Базовые методы (проверка Vulkan, запуск игры)
│   ├── download_cache.py       # Дедуплицирующий кэш загрузок (single-flight, HEAD-ревалидация)
│   ├── download_tools.py       # Скачивание файлов и распаковка архивов (параллельно)
│   ├── gui_tools.py            # Графический интерфейс (PyQt6)
│   ├── task_manager.py         # QThreadPool + сигналы: фоновые задачи для GUI
│   ├── bmods_tools.py          # Управление модами и приоритетами (потокобезопасно)
│   ├── upd_tools.py            # Обновление и удаление модов (сервисный слой)
│   ├── async_upd_tools.py      # Совместимые QThread-шимы над сервисами
│   ├── launch.sh / launch.bat  # Скрипты запуска
│   └── flaunch.pyw / launch.pyw # Запуск приложения (.pyw - без консоли)
├── baseq3/                    # Базовая папка игры
│   └── mods/                  # Моды игры
├── check_priority/            # Тесты приоритета
├── mod_tree/                  # Дерево файлов модов
└── ui/                        # UI файлы
```

Подробно о новой архитектуре (потоки, дедупликация загрузок, надёжность,
скорость проверки обновлений) — см. [ARCHITECTURE.md](ARCHITECTURE.md).

## Архитектура

### Главный класс `MainWindow` (gui_tools.py)
- Окно приложения с 2 вкладками:
  1. **Launch** — запуск игры
  2. **Mods** — управление модами (таблица с модами)
- Терминал для вывода логов
- Анимации вкладок и элементов UI
- Система уведомлений (ToastNotification)

## Файлы и их назначение

### engines/base_methods.py

**Функции:**
1. `check_vulkan_support()` — проверяет наличие Vulkan Loader и совместимых GPU
2. `check_url(url)` — проверяет доступность URL
3. `caption()` — вывод контактов автора
4. `furl(url)` — замена частей URL (на основе config)
5. `get_relative_paths(folder_path)` — получает список путей файлов в директории
6. `launch(args, args2='', force_ogl=False)` — запускает игру Q3:
   - Проверяет наличие Vulkan/OpenGL движков
   - Автоматически выбирает Vulkan (если доступен)
   - Запускает с аргументами

**Классы:**
1. `C_INFO` — хранит конфигурацию (OS, branch, repo URL)
2. `UpdateWorker` — рабочий поток для обновления (QThread)
3. `ErrorDialog` — окно ошибки с кнопкой "Updating..."

---

### engines/download_tools.py

**Функции:**
1. `downloader(file_url, file_path, file_name, skip=False, max_attempts=10)` — скачивает файлы:
   - Поддержка Range Requests для докачки
   - Отображение прогресс-бара
   - Проверка целостности файла
   - Автоматические повторные попытки при ошибках

2. `unziper(file_url, name, file_paths=[], skip=False, wanted_paths=None)` — распаковка архивов:
   - Скачивает архив из cache
   - Извлекает только нужные пути (wanted_paths)
   - Возвращает список установленных файлов

3. `download(conf_file, skip=False, wanted_paths=None)` — обработка конфигурации скачивания:
   - Чтение .dconf файлов
   - Поддержка двух типов записей:
     - `'a'` — архив (archive)
     - `'f'` — отдельный файл (file)
   - Вызов unziper или downloader в зависимости от типа

---

### engines/upd_tools.py

**Функции:**
1. `get_modlist()` — загружает список модов из GitHub API
2. `autoupdate(skip=False)` — автоматическое обновление всех модов:
   - Сортировка по приоритету (branch, index)
   - Обновление каждого мода в порядке
   - Проверка приоритета после обновления

3. `get_git_hash(repo)` — получает SHA-хэш последней версии с GitHub API

4. `get_version(repo_name)` — получает версию мода:
   - `version_type='url'` — скачивает версию с URL
   - `version_type='git'` — получает git hash
   - `version_type='version'` — использует статическую версию

5. `get_updates()` — определяет, какие моды требуют обновления

6. `update(repo_name, repare=False)` — установка/обновление мода:
   - Скачивает .dconf конфигурацию
   - Распаковывает архивы
   - Сохраняет манифест установленных файлов
   - Восстанавливает файлы более приоритетных модов

7. `_rm(repo_name)` — удаление мода:
   - Определение типа мода (high-priority или low-priority)
   - Восстановление файлов более низких приоритетов
   - Удаление файлов мода
   - Блокировка удаления файлов более высоких приоритетов

8. `remove(repo_name)` — обертка над `_rm`, сохраняет состояние

---

### engines/bmods_tools.py

**Класс `bmod` (глобальный экземпляр `bmod_conf`):**

**Инициализация:**
- Загрузка состояния модов из `mod_tree/{mod_branch}.bmod`
- Загрузка манифестов всех модов

**Основные методы:**

1. `__getitem__(key)` — получение версии мода по имени
2. `__setitem__(key, value)` — установка версии мода (`version`, `tag`):
   - `version is None` — удаление тега
   - `version is not None` — установка нового мода

3. `mod_list()` — возвращает список имён установленных модов

4. `save()` — сохраняет состояние в файл

5. `priority_of(repo_name, file_count=None)` — приоритет мода по размеру манифеста: `(-file_count, name)`, больше файлов = ниже приоритет

6. `priority_order(repo_names, file_counts=None)` — сортировка по возрастанию приоритета (большие моды первыми)

7. `file_count(repo_name)` — число файлов в манифесте мода

8. `_load_all_manifests()` — загрузка манифестов всех модов

9. `has_manifest(repo_name)` — проверка наличия манифеста

10. `save_manifest(repo_name, files)` — сохранение манифеста мода

11. `load_manifest(repo_name)` — получение списка файлов мода

12. `load_manifest_tree(repo_name)` — получение дерева файлов мода

13. `delete_manifest(repo_name)` — удаление манифеста

14. `build_ownership()` — построение владения файлами:
    - Возвращает словарь `path -> (repo_name, priority)`
    - При пересечении побеждает мод с меньшим числом файлов

15. `owner_of(path)` — владелец конкретного файла

---

### engines/gui_tools.py

**Классы:**

1. `ToastNotification(parent, message, level, duration, width)` — всплывающее уведомление:
   - Анимация появления/исчезновения
   - Стек уведомлений (каждое новое ниже предыдущего)
   - Уровни: error, warning, info, success
   - Методы: `show_error()`, `show_warning()`, `show_info()`, `show_success()`

2. `DragHandle(parent, height, opacity)` — полоска для перетаскивания окна

3. `Terminal(parent, redirect_stdout, redirect_stderr, background_path, darken)` — терминал:
   - Перехват stdout/stderr
   - Фоновая картинка
   - Цвет текста
   - Методы: `write()`, `flush()`, `restore()`

4. `ModTableWidget(parent, window, background_path, darken)` — таблица модов:
   - 3 колонки: Name, Description, Action
   - Автоматическая прокрутка
   - Сигнал `mod_button_clicked(row, mod_name)`
   - Методы: `add_mod_row()`, `populate()`, `clear_mods()`

5. `Ui_MainWindow` — генерация UI:
   - Загрузка иконок вкладок
   - Анимация панели вкладок
   - Скрытая кнопка закрытия в правом верхнем углу
   - Анимация при наведении курсора

6. `MainWindow` — главное окно:
   - Центр экрана при запуске
   - Запуск игры (`launch()`)
   - Обновление статусов (`upd_status()`)
   - Управление терминалом (`open_terminal()`, `close_terminal()`)
   - Старт обновления (`start_update()`)

---

### engines/async_upd_tools.py

**Классы:**

1. `AutoUpdate` — автоматическое обновление всех модов:
   - Получение списка обновлений
   - Вызов `autoupdate()`
   - Сигнал `result_ready(bool)`

2. `Update(repo_name)` — обновление конкретного мода:
   - Вызов `update(repo_name)`
   - Сигнал `result_ready(bool)`

3. `Remove(repo_name)` — удаление мода:
   - Вызов `remove(repo_name)`
   - Сигнал `result_ready(bool)`

---

### engines/flaunch.pyw

**Классы:**

1. `FDownload` — первый этап загрузки:
   - Создание директорий baseq3, osp/demos, cache
   - Скачивание base.dconf
   - Автоматическое обновление

2. `MDownload` — второй этап загрузки:
   - Получение списка модов из GitHub API

---

### engines/launch.pyw

**Классы:**

1. `Get_Upd` — проверка обновлений:
   - Получение списка модов
   - Определение обновлений
   - Сигнал `result_ready(bool)`

---

## Структура данных модов

### Приоритет по размеру манифеста

Ручного `tag_order.txt` больше нет. Приоритет мода выводится из числа
файлов в его манифесте: **чем больше файлов — тем ниже приоритет**
(большие сборки — база), чем меньше — тем выше (фокусированные моды
перекрывают файлы больших). Ключ: `(-file_count, name)`; при равном
числе файлов побеждает имя (детерминированный тай-брейк). Порядок
глобальный, без веток: при пересечении файлов выигрывает меньший мод.
Для ещё не установленных модов `autoupdate` предсказывает размер по
скачанным архивам (`count_archive_files`).

### Формат файла `{mod_branch}.bmod`

```
tag1;name1|version1
tag2;name2|version2
...
```

---

## Директории

### mod_tree/branch.txt

```
основная_ветка
mod_ветка
https://repo.url
linux
```

### download_confs/

Хранилище .dconf файлов загрузок.

### temp_files/

Временная директория распаковки архивов.

### cache/

Кеширование скачиваемых архивов.

---

## Сигналы (PyQt6)

- `mod_button_clicked(row, mod_name)` — клик по кнопке в таблице модов
- `finished` — завершение задачи (Update, Remove, AutoUpdate)
- `result_ready` — готовность результата

---

## Команды запуска

```bash
# Первый запуск
./flaunch.pyw

# Обновление
./launch.pyw upd

# Обычный запуск
./launch.sh
```

---

## Примеры использования

```python
from gui_tools import MainWindow, ToastNotification
from gui_tools import ModTableWidget

window = MainWindow()
window.show()

# Вывод уведомления
ToastNotification.show_error(window.centralwidget, "Ошибка")
ToastNotification.show_info(window.centralwidget, "Инфо")

# Таблица модов
table = ModTableWidget()
table.populate(modlist)
table.connect_window(window)
```

---

## Контакты

Telegram: https://telegram.me/konstalker

GitHub Issues: https://github.com/konstalker/Q3V-1D/issues
