"""Installed-mod state: ``{tag: [name, version]}`` + per-mod file manifests.

File formats are unchanged from the original launcher:

* ``mod_tree/{mod_branch}.bmod`` -- ``tag;name|version`` per line
  (``@`` = ``../version``, ``$`` = ``../sversion`` placeholders on load).
* ``mod_tree/{mod_branch}.tree`` -- one tab-indented tree for ALL mods'
  manifests (see the format comment below).
* ``mod_tree/tag_order.txt`` -- ``[branch]`` sections, tags in ascending
  priority order within each branch.

What changed vs. the original implementation (reliability/threading):

* Every public method is guarded by an ``RLock`` -- worker threads may
  read/write state concurrently without corrupting it.
* All writes are atomic (temp file in the same dir + ``os.replace``):
  a crash/power loss mid-save can no longer truncate ``.bmod``/``.tree``.
* ``priority_of_tag`` / ``__getitem__`` are O(1) (cached indexes instead
  of linear scans + a warning print on every single call).
* ``build_ownership()`` is cached and invalidated on any mutation
  (``owner_of()`` used to rebuild the whole map per call).
* ``delete_manifest()`` actually removes the mod: the old code compared
  ``tag != repo_name`` (different namespaces -- never matched) and left
  both the ``.bmod`` line and the in-memory ``mod_info`` entry behind,
  so "removed" mods resurrected on the next save.
"""

from base_methods import ENGINES_DIR, c_info
import os
import threading
from pathlib import Path

MANIFEST_FILE = f'./mod_tree/{c_info.mod_branch}.tree'
TAG_ORDER_FILE = './mod_tree/tag_order.txt'


# ---------------------------------------------------------------------------
# Manifest tree format: plain text, tab = nesting level, one file for all
# mods (top level = mod name).  Stored per-mod file LISTS (not "current
# owner per path"): ownership is computed from lists + tag priorities, so
# removing a high-priority mod can hand its files back to the mod below.
# ---------------------------------------------------------------------------

def _normalize_path(path):
    return os.path.normpath(path).replace('\\', '/')


def _paths_to_tree(paths):
    root = {}
    for p in paths:
        parts = [part for part in _normalize_path(p).split('/') if part and part != '.']
        node = root
        for part in parts:
            node = node.setdefault(part, {})
    return root


def _tree_to_lines(tree, depth=0):
    lines = []
    for name in sorted(tree.keys()):
        lines.append('\t' * depth + name)
        children = tree[name]
        if children:
            lines.extend(_tree_to_lines(children, depth + 1))
    return lines


def tree_text(paths):
    """Плоский список путей -> текст дерева с отступами."""
    return '\n'.join(_tree_to_lines(_paths_to_tree(paths)))


def text_to_tree(text):
    """Текст дерева с отступами -> вложенный dict."""
    root = {}
    stack = [(-1, root)]
    for raw_line in text.split('\n'):
        if not raw_line.strip('\t').strip():
            continue
        stripped = raw_line.lstrip('\t')
        depth = len(raw_line) - len(stripped)
        name = stripped.rstrip('\n')
        while stack and stack[-1][0] >= depth:
            stack.pop()
        parent = stack[-1][1] if stack else root
        node = parent.setdefault(name, {})
        stack.append((depth, node))
    return root


def tree_to_paths(tree, prefix=''):
    """Вложенный dict -> плоский список путей (для сравнения владения файлами)."""
    paths = []
    for name, children in tree.items():
        full = f'{prefix}/{name}' if prefix else name
        if children:
            paths.extend(tree_to_paths(children, full))
        else:
            paths.append(full)
    return paths


def _atomic_write_text(path, text):
    """Write *text* to *path* atomically (temp + fsync + os.replace)."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.tmp.{os.getpid()}.{threading.get_ident()}")
    with open(tmp, 'w', encoding='utf-8') as f:
        f.write(text)
        f.flush()
        try:
            os.fsync(f.fileno())
        except OSError:
            pass
    os.replace(tmp, path)


def _resolve_mod_tree_dir(base_dir=None):
    """mod_tree dir: explicit *base_dir*, else ./mod_tree, else next to this file."""
    if base_dir is not None:
        return Path(base_dir) / "mod_tree"
    cwd_dir = Path("./mod_tree")
    if cwd_dir.is_dir():
        return cwd_dir
    return ENGINES_DIR / "mod_tree"


class bmod:
    """
    Хранит по одному активному моду на тег: {tag: [name, version]}.
    Инвариант "1 тег — 1 мод" соблюдается на уровне __setitem__: установка
    нового мода под тем же тегом просто перезаписывает запись, старое имя
    там больше не значится установленным (реальное удаление файлов —
    забота вызывающего кода, см. upd_tools.update()).

    Thread-safe: all public operations take ``self._lock`` (RLock).
    ``base_dir``/``mod_branch`` overrides exist for tests/offline use;
    the launcher uses the defaults (./mod_tree relative to engines/).
    """

    def __init__(self, base_dir=None, mod_branch=None):
        self._lock = threading.RLock()
        self._base_dir = Path(base_dir) if base_dir is not None else None
        self._mod_tree_dir = _resolve_mod_tree_dir(base_dir)

        if mod_branch is not None:
            self._mod_branch = mod_branch
        elif base_dir is not None:
            branch_file = self._mod_tree_dir / "branch.txt"
            self._mod_branch = c_info.mod_branch
            if branch_file.exists():
                lines = branch_file.read_text(encoding='utf-8').split('\n')
                if len(lines) > 1 and lines[1]:
                    self._mod_branch = lines[1]
        else:
            self._mod_branch = c_info.mod_branch

        self._bmod_path = self._mod_tree_dir / f"{self._mod_branch}.bmod"
        self._manifest_path = self._mod_tree_dir / f"{self._mod_branch}.tree"
        self._tag_order_path = self._mod_tree_dir / "tag_order.txt"

        self.mod_info = {}
        self._by_name = {}            # name -> (tag, version)
        self._tag_priority = {}       # tag -> (branch, index)
        self._unknown_tags_warned = set()
        self._ownership_cache = None

        v, sv = self._read_version_files()
        with open(self._bmod_path, 'r') as mod_branch_file:
            for line in mod_branch_file.read().rstrip().split('\n'):
                if not line:
                    continue
                parts = line.split(';')
                tag, entries = parts[0], parts[1:]
                if not entries:
                    continue
                # На тег допустима только одна активная запись — берём последнюю.
                name, version = entries[-1].split('|')
                if version == '@':
                    version = v
                elif version == '$':
                    version = sv
                self.mod_info[tag] = [name, version]
        self._rebuild_name_index()
        self._load_tag_order()
        self._manifests = self._load_all_manifests()

    # -- internal helpers (lock held or init-time) -------------------------

    def _read_version_files(self):
        def _read(candidates):
            for cand in candidates:
                if cand and os.path.exists(cand):
                    with open(cand, 'r') as f:
                        return f.read().rstrip()
            return ""

        if self._base_dir is not None:
            root = self._base_dir.parent
            return _read([root / "version"]), _read([root / "sversion"])
        return (
            _read(["../version", ENGINES_DIR.parent / "version"]),
            _read(["../sversion", ENGINES_DIR.parent / "sversion"]),
        )

    def _rebuild_name_index(self):
        self._by_name = {
            name: (tag, version) for tag, (name, version) in self.mod_info.items()
        }

    def _invalidate_ownership(self):
        self._ownership_cache = None

    # -- basic mapping protocol ---------------------------------------------

    def __getitem__(self, key):
        with self._lock:
            entry = self._by_name.get(key)
            return entry[1] if entry else '0'

    def __setitem__(self, key, value):
        """
        bmod_conf[key] = version, tag

        version is not None -> key становится единственным модом под этим tag
                                (полностью заменяет то, что там было).
        version is None     -> запись тега стирается целиком (тег снова
                                свободен), но только если key совпадает с
                                текущим активным модом этого tag (защита от
                                случайной отмены чужой/более новой записи).
        """
        version, tag = value
        with self._lock:
            if version is None:
                current = self.mod_info.get(tag)
                if current and current[0] == key:
                    del self.mod_info[tag]
                    self._by_name.pop(key, None)
                    self._invalidate_ownership()
                return

            old = self.mod_info.get(tag)
            if old and old[0] != key:
                self._by_name.pop(old[0], None)
            self.mod_info[tag] = [key, version]
            self._by_name[key] = (tag, version)
            self._invalidate_ownership()

    def mod_list(self):
        with self._lock:
            return list(self._by_name.keys())

    def snapshot(self):
        """Thread-safe copy: list of (tag, name, version)."""
        with self._lock:
            return [(tag, name, version) for tag, (name, version) in self.mod_info.items()]

    def get_by_tag(self, tag):
        """(name, version) currently occupying *tag*, or None."""
        with self._lock:
            entry = self.mod_info.get(tag)
            return (entry[0], entry[1]) if entry else None

    def tag_of(self, repo_name):
        """Tag under which *repo_name* is installed, or None."""
        with self._lock:
            entry = self._by_name.get(repo_name)
            return entry[0] if entry else None

    def save(self):
        with self._lock:
            lines = [f'{tag};{name}|{version}\n' for tag, (name, version) in self.mod_info.items()]
            _atomic_write_text(self._bmod_path, ''.join(lines))
        print('saved')

    def __iter__(self):
        with self._lock:
            return iter(list(self.mod_info.keys()))

    def __contains__(self, x):
        with self._lock:
            return x in self._by_name

    # -----------------------------------------------------------------
    # Tag priority system by branch
    #
    # mod_tree/tag_order.txt is divided into sections [branch]. Within a
    # section tags are listed from "base" to "addons"; the index inside
    # its own branch is the priority.  Priority is a tuple
    # (branch, index); comparison only makes sense within one branch.
    # A tag registered in no branch gets its own unique branch
    # (unregistered:<tag>) so it is guaranteed never to silently win or
    # lose against unrelated mods -- a real file overlap then warns.
    # -----------------------------------------------------------------

    def _load_tag_order(self):
        self._tag_order = {}  # branch_name -> [tags по возрастанию приоритета]
        self._tag_priority = {}
        self._unknown_tags_warned = set()

        if not os.path.exists(self._tag_order_path):
            return

        branch = None
        with open(self._tag_order_path, 'r') as f:
            for raw_line in f.read().split('\n'):
                line = raw_line.split('#', 1)[0].strip()  # '#' - комментарии
                if not line:
                    continue
                if line.startswith('[') and line.endswith(']'):
                    branch = line[1:-1].strip()
                    self._tag_order.setdefault(branch, [])
                elif branch is not None:
                    self._tag_order[branch].append(line)
                else:
                    print('[warning] tag "{}" is outside any section in {}'.format(line, self._tag_order_path))

        for branch_name, tags in self._tag_order.items():
            for index, tag in enumerate(tags):
                self._tag_priority[tag] = (branch_name, index)
        self._invalidate_ownership()

    def reload_tag_order(self):
        with self._lock:
            self._load_tag_order()

    def priority_of_tag(self, tag):
        """Return (branch, index_within_branch). O(1), warns once per tag."""
        with self._lock:
            priority = self._tag_priority.get(tag)
            if priority is not None:
                return priority
            priority = (f'unregistered:{tag}', 0)
            self._tag_priority[tag] = priority
            if tag not in self._unknown_tags_warned:
                self._unknown_tags_warned.add(tag)
                print('[warning] tag "{}" not registered in any section of {}'.format(tag, self._tag_order_path))
            return priority

    def priority_of(self, repo_name, modlist=None):
        """Приоритет мода. Для уже установленного мода тег известен из
        собственного состояния bmod; для ещё не установленного нужно
        передать modlist (index.json), чтобы узнать его тег."""
        with self._lock:
            entry = self._by_name.get(repo_name)
            if entry:
                return self.priority_of_tag(entry[0])
        if modlist and repo_name in modlist:
            return self.priority_of_tag(modlist[repo_name]['tag'])
        raise KeyError(
            f'{repo_name} не установлен и modlist не передан — не могу узнать тег/приоритет'
        )

    # -----------------------------------------------------------------
    # Манифесты (дерево файлов, которые реально положил на диск мод) —
    # все моды в одном файле, читается один раз при старте и держится в
    # памяти; каждое изменение атомарно перезаписывает файл целиком.
    # Источник истины — только уже свершившаяся распаковка (save_manifest
    # вызывается с фактическим списком установленных файлов).
    # -----------------------------------------------------------------

    def _load_all_manifests(self):
        if not os.path.exists(self._manifest_path):
            return {}
        with open(self._manifest_path, 'r') as f:
            tree = text_to_tree(f.read())
        return {repo_name: tree_to_paths(subtree) for repo_name, subtree in tree.items()}

    def _save_all_manifests(self):
        # Caller must hold self._lock (or be in __init__).
        tree = {repo_name: _paths_to_tree(paths) for repo_name, paths in self._manifests.items() if paths}
        _atomic_write_text(self._manifest_path, '\n'.join(_tree_to_lines(tree)))

    def has_manifest(self, repo_name):
        with self._lock:
            return bool(self._manifests.get(repo_name))

    def save_manifest(self, repo_name, files):
        """files — плоский список путей, как их возвращает download_tools.download()."""
        with self._lock:
            self._manifests[repo_name] = sorted(set(_normalize_path(f) for f in files if f))
            self._save_all_manifests()
            self._invalidate_ownership()

    def load_manifest(self, repo_name):
        """Плоский список путей мода. [] если манифеста ещё нет (первая установка)."""
        with self._lock:
            return list(self._manifests.get(repo_name, []))

    def load_manifest_tree(self, repo_name):
        """Вложенный dict — удобно для GUI (чекбоксы по папкам, "половина сборки")."""
        with self._lock:
            return _paths_to_tree(self._manifests.get(repo_name, []))

    def delete_manifest(self, repo_name):
        """Remove the mod's manifest AND its mod_info entry, persist both.

        (The old version filtered the .bmod file by ``tag != repo_name``
        -- tag and mod name are different namespaces, so it never matched
        -- and left mod_info untouched, resurrecting the mod on save.)
        """
        with self._lock:
            if repo_name in self._manifests:
                del self._manifests[repo_name]
                self._save_all_manifests()

            entry = self._by_name.pop(repo_name, None)
            if entry is not None:
                tag = entry[0]
                current = self.mod_info.get(tag)
                if current and current[0] == repo_name:
                    del self.mod_info[tag]
                lines = [f'{t};{n}|{v}\n' for t, (n, v) in self.mod_info.items()]
                _atomic_write_text(self._bmod_path, ''.join(lines))
            self._invalidate_ownership()

    # -----------------------------------------------------------------
    # Владение файлами (cached; invalidated on any mutation)
    # -----------------------------------------------------------------

    def build_ownership(self):
        """path -> (repo_name, priority) для всех активных модов.
        При пересечении путей внутри одной ветки побеждает более высокий
        индекс. Пересечение между РАЗНЫМИ ветками не должно происходить
        по конфигурации — вместо угадывания победителя печатается
        предупреждение, текущий владелец не меняется."""
        with self._lock:
            if self._ownership_cache is not None:
                return dict(self._ownership_cache)

            owners = {}
            for tag, (repo_name, _version) in self.mod_info.items():
                priority = self.priority_of_tag(tag)
                for path in self._manifests.get(repo_name, []):
                    current = owners.get(path)
                    if current is None:
                        owners[path] = (repo_name, priority)
                        continue

                    current_repo, current_priority = current
                    if current_repo == repo_name:
                        continue

                    if current_priority[0] != priority[0]:
                        print(f'[warning] {path}: делят {current_repo} (ветка {current_priority[0]}) '
                              f'и {repo_name} (ветка {priority[0]}) — ветки не связаны в tag_order.txt, '
                              f'оставляю текущего владельца')
                        continue

                    if priority[1] > current_priority[1]:  # БОЛЬШИЙ индекс побеждает
                        owners[path] = (repo_name, priority)
            self._ownership_cache = owners
            return dict(owners)

    def owner_of(self, path):
        return self.build_ownership().get(_normalize_path(path))

    def check_priority_sanity(self):
        """Heuristic only (not the source of truth): within one branch a
        higher-priority mod is usually more focused and touches FEWER
        files.  If it touches >5x more than the one below, the order in
        tag_order.txt is probably swapped.  Only prints a warning."""
        with self._lock:
            tag_order = {b: list(tags) for b, tags in self._tag_order.items()}
            mod_info = {t: list(v) for t, v in self.mod_info.items()}
            manifests = {k: list(v) for k, v in self._manifests.items()}

        for branch, tags in tag_order.items():
            sized = []
            for t in tags:
                entry = mod_info.get(t)
                if not entry:
                    continue
                repo_name = entry[0]
                files = manifests.get(repo_name)
                if not files:
                    continue  # mod appeared before manifests existed
                sized.append((t, repo_name, len(files)))

            for (tag_lo, repo_lo, n_lo), (tag_hi, repo_hi, n_hi) in zip(sized, sized[1:]):
                if n_lo and n_hi and n_hi > n_lo * 5:
                    print('[warning] Branch "{}": {} (tag {}, priority higher) '
                          'touches {}x more files than {} (tag {}, '
                          'priority lower) - typically it should be reversed, check order in tag_order.txt'.format(
                        branch, repo_hi, tag_hi, n_hi // n_lo, repo_lo, tag_lo))


bmod_conf = bmod()
