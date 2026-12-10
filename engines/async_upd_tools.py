"""Backwards-compatible QThread shims over the service layer.

The GUI now uses :class:`task_manager.TaskManager`, but these classes
keep their old public API (``AutoUpdate()``, ``Update(repo_name)``,
``Remove(repo_name)``, ``result_ready(bool)``) for any external callers.
Unlike the originals they report failure honestly: ``result_ready``
emits ``False`` (and ``failed(str)`` fires) when the operation raised,
instead of unconditionally emitting ``True``.
"""

import traceback

from PyQt6 import QtCore

import upd_tools


class _Base(QtCore.QThread):
    result_ready = QtCore.pyqtSignal(bool)
    failed = QtCore.pyqtSignal(str)

    def _run_guarded(self, fn):
        try:
            fn()
        except Exception as e:  # noqa: BLE001
            traceback.print_exc()
            self.failed.emit(f"{type(e).__name__}: {e}")
            self.result_ready.emit(False)
            return
        self.result_ready.emit(True)


class AutoUpdate(_Base):
    def run(self):
        self._run_guarded(lambda: upd_tools.autoupdate())


class Update(_Base):
    def __init__(self, repo_name, parent=None):
        super().__init__(parent)
        self.repo_name = repo_name

    def run(self):
        self._run_guarded(lambda: upd_tools.update(self.repo_name))


class Remove(_Base):
    def __init__(self, repo_name, parent=None):
        super().__init__(parent)
        self.repo_name = repo_name

    def run(self):
        self._run_guarded(lambda: upd_tools.remove(self.repo_name))
