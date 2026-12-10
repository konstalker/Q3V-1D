"""Qt threading layer: run service calls on a QThreadPool, report via signals.

Design (replaces the old one-QThread-subclass-per-operation approach in
``async_upd_tools``/``launch.pyw``/``flaunch.pyw``, which had no tracking,
no cancellation, always reported success, and let the GUI thread do
network I/O in places):

* The GUI thread only touches widgets.  All blocking work (network,
  disk, archive extraction) runs in ``QRunnable`` tasks on a bounded
  ``QThreadPool`` owned by :class:`TaskManager`.
* Tasks receive ``(progress_cb, cancel_event, log_cb)`` -- the same
  Qt-free callback convention the service layer (``upd_tools``,
  ``download_tools``, ``download_cache``) uses.  Progress/log travel
  back exclusively through Qt signals (queued connections), so worker
  threads never touch widgets.
* Cancellation is cooperative: ``cancel(task_id)`` sets a
  ``threading.Event`` that downloads/checks poll; a cancelled task
  finishes with ``ok=False, error="cancelled"``.
* ``task_finished(task_id, ok, error, result)`` carries the return
  value, so e.g. an update-check task can hand the GUI both the
  "needs update" flag and the already-fetched modlist -- the GUI never
  needs to call ``get_modlist()`` (network!) itself.
* Duplicate submissions for the same label are prevented by callers via
  :meth:`TaskManager.has_running`; the manager itself tracks tasks by
  id and emits ``all_finished`` when the pool drains.
"""

import threading
import traceback
import uuid

from PyQt6.QtCore import QObject, QRunnable, QThreadPool, pyqtSignal

__all__ = ["TaskManager"]


class _TaskSignals(QObject):
    started = pyqtSignal(str, str)            # task_id, label
    progress = pyqtSignal(str, int, str)      # task_id, percent(-1=unknown), message
    log = pyqtSignal(str)                     # message
    finished = pyqtSignal(str, bool, str, object)  # task_id, ok, error, result


class _Task(QRunnable):
    def __init__(self, task_id, label, fn, signals):
        super().__init__()
        self.task_id = task_id
        self.label = label
        self.fn = fn
        self.signals = signals
        self.cancel_event = threading.Event()
        self.setAutoDelete(False)

    def run(self):
        signals = self.signals
        signals.started.emit(self.task_id, self.label)

        def progress_cb(current=None, total=None, message=None):
            # Accept both (done, total) counts and (percent, message).
            if message is None and isinstance(total, str):
                message, total = total, None
            if current is None:
                percent = -1
            elif total:
                try:
                    percent = int(100 * current / total)
                except Exception:
                    percent = -1
            elif isinstance(current, float) and 0.0 <= current <= 1.0:
                percent = int(current * 100)
            elif isinstance(current, int) and 0 <= current <= 100 and total is None:
                percent = current
            else:
                percent = -1
            signals.progress.emit(self.task_id, percent, str(message or ""))

        def log_cb(message):
            signals.log.emit(str(message))

        try:
            if self.cancel_event.is_set():
                raise InterruptedError("cancelled")
            result = self.fn(progress_cb, self.cancel_event, log_cb)
            signals.finished.emit(self.task_id, True, "", result)
        except InterruptedError:
            signals.finished.emit(self.task_id, False, "cancelled", None)
        except Exception as e:  # noqa: BLE001 - reported to the GUI
            traceback.print_exc()
            signals.finished.emit(
                self.task_id, False, f"{type(e).__name__}: {e}", None
            )


class TaskManager(QObject):
    """Owns the QThreadPool and the lifecycle of background tasks."""

    task_started = pyqtSignal(str, str)
    task_progress = pyqtSignal(str, int, str)
    task_finished = pyqtSignal(str, bool, str, object)
    log_message = pyqtSignal(str)
    all_finished = pyqtSignal()

    def __init__(self, max_threads=4, parent=None):
        super().__init__(parent)
        self._pool = QThreadPool(self)
        self._pool.setMaxThreadCount(max(1, int(max_threads)))
        self._signals = _TaskSignals(self)
        self._signals.started.connect(self.task_started.emit)
        self._signals.progress.connect(self.task_progress.emit)
        self._signals.log.connect(self.log_message.emit)
        self._signals.finished.connect(self._on_task_finished)

        self._lock = threading.Lock()
        self._tasks = {}  # task_id -> (label, _Task)

    # -- submission ----------------------------------------------------

    def submit(self, label, fn):
        """Run ``fn(progress_cb, cancel_event, log_cb)`` in the pool.

        Returns the task id (str).  ``fn``'s return value is delivered
        via :attr:`task_finished`.
        """
        task_id = uuid.uuid4().hex
        task = _Task(task_id, label, fn, self._signals)
        with self._lock:
            self._tasks[task_id] = (label, task)
        self._pool.start(task)
        return task_id

    def has_running(self, label_prefix=None):
        """True if a task (optionally with label starting with
        *label_prefix*) is currently running/queued."""
        with self._lock:
            if label_prefix is None:
                return bool(self._tasks)
            return any(
                label.startswith(label_prefix)
                for label, _task in self._tasks.values()
            )

    # -- cancellation / shutdown ----------------------------------------

    def cancel(self, task_id):
        with self._lock:
            entry = self._tasks.get(task_id)
        if entry is not None:
            entry[1].cancel_event.set()

    def cancel_all(self):
        with self._lock:
            tasks = list(self._tasks.values())
        for _label, task in tasks:
            task.cancel_event.set()

    def wait_for_done(self, timeout_ms=-1):
        return self._pool.waitForDone(timeout_ms)

    # -- internals -------------------------------------------------------

    def _on_task_finished(self, task_id, ok, error, result):
        with self._lock:
            self._tasks.pop(task_id, None)
            drained = not self._tasks
        self.task_finished.emit(task_id, ok, error, result)
        if drained:
            self.all_finished.emit()
