"""Base helpers: branch config (``c_info``/``furl``), Vulkan check, game launch.

Kept import-compatible with the old module (``c_info``, ``furl``,
``check_url``, ``check_vulkan_support``, ``caption``,
``get_relative_paths``, ``launch``, ``UpdateWorker``, ``ErrorDialog``,
``show_error``), with fixes:

* ``launch()`` actually appends ``args2`` (it was silently dropped) and
  no longer shells out to ``chmod`` via ``os.system``.
* ``check_vulkan_support()`` destroys the VkInstance it creates (the old
  code returned before the destroy -- unreachable code) and caches the
  result: probing Vulkan on every launch is expensive.
* ``check_url()`` uses HEAD instead of a full GET.
* Config lookup falls back to this file's directory when the CWD is not
  ``engines/`` (the launcher always cd's there, tests may not).
* Qt classes are optional: importing this module must not fail on a
  headless box without PyQt6 -- only *using* the dialogs requires Qt.
"""

import os
import shlex
import subprocess
import threading
import urllib.error
import urllib.request
from pathlib import Path

__all__ = [
    "ENGINES_DIR",
    "c_info",
    "C_INFO",
    "furl",
    "check_url",
    "check_vulkan_support",
    "caption",
    "get_relative_paths",
    "launch",
    "UpdateWorker",
    "ErrorDialog",
    "show_error",
    "updated",
]

ENGINES_DIR = Path(__file__).resolve().parent


def _find_file(*candidates):
    """First existing path among *candidates* (relative ones tried as-is)."""
    for cand in candidates:
        if cand and os.path.exists(cand):
            return str(cand)
    return str(candidates[0]) if candidates else ""


def caption():
    print("contacts of creator: https://telegram.me/konstalker")
    print("you can add issue on github: https://github.com/konstalker/Q3V-1D/issues")
    print("thank you for use Q3V#1D")


class C_INFO:
    """Branch/repo configuration from ``mod_tree/branch.txt``.

    Lines: compilation_branch, mod_branch, repo_url, s_data (OS tag).
    """

    def __init__(self, branch_file=None):
        path = branch_file or _find_file(
            "./mod_tree/branch.txt", ENGINES_DIR / "mod_tree" / "branch.txt"
        )
        with open(path, "r") as f:
            lines = f.read().split("\n")
        self.compilation_branch = lines[0] if len(lines) > 0 else ""
        self.mod_branch = lines[1] if len(lines) > 1 else ""
        self.repo_url = lines[2] if len(lines) > 2 else ""
        self.s_data = lines[3] if len(lines) > 3 else ""
        self.values = [["[OS]", self.s_data],
                       ["[CBRANCH]", self.compilation_branch],
                       ["[RURL]", self.repo_url]
                      ]


c_info = C_INFO()


def furl(url):
    """Expand ``[OS]`` / ``[CBRANCH]`` / ``[RURL]`` placeholders in *url*."""
    if not isinstance(url, str):
        return url
    for placeholder, value in c_info.values:
        url = url.replace(placeholder, value)
    return url


def check_url(url):
    """True if *url* answers (HEAD first, tiny ranged GET as fallback)."""
    headers = {"User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64)"}
    try:
        req = urllib.request.Request(url, headers=headers, method="HEAD")
        with urllib.request.urlopen(req, timeout=5) as resp:
            status = resp.getcode() if callable(getattr(resp, "getcode", None)) else getattr(resp, "status", None)
            if status == 200:
                return True
            if status not in (405, 501):
                return False
    except Exception:
        pass
    try:
        req = urllib.request.Request(url, headers={**headers, "Range": "bytes=0-0"})
        with urllib.request.urlopen(req, timeout=5) as resp:
            status = resp.getcode() if callable(getattr(resp, "getcode", None)) else getattr(resp, "status", None)
            return status in (200, 206)
    except Exception:
        return False


_vulkan_cache = None
_vulkan_lock = threading.Lock()


def check_vulkan_support() -> bool:
    """Honestly probe Vulkan: loader present, VkInstance creatable, >=1 GPU.

    Result is cached for the process lifetime (probing is not free and
    the answer cannot change while the launcher runs).
    """
    global _vulkan_cache
    with _vulkan_lock:
        if _vulkan_cache is not None:
            return _vulkan_cache
        _vulkan_cache = _probe_vulkan()
        return _vulkan_cache


def _probe_vulkan() -> bool:
    instance = None
    try:
        import vulkan as vk

        app_info = vk.VkApplicationInfo(
            sType=vk.VK_STRUCTURE_TYPE_APPLICATION_INFO,
            pApplicationName="VulkanCheck",
            applicationVersion=vk.VK_MAKE_VERSION(1, 0, 0),
            pEngineName="NoEngine",
            engineVersion=vk.VK_MAKE_VERSION(1, 0, 0),
            apiVersion=vk.VK_API_VERSION_1_0,
        )
        create_info = vk.VkInstanceCreateInfo(
            sType=vk.VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            pApplicationInfo=app_info,
        )
        instance = vk.vkCreateInstance(create_info, None)
        devices = vk.vkEnumeratePhysicalDevices(instance)
        return len(devices) > 0
    except Exception:
        return False
    finally:
        if instance is not None:
            try:
                import vulkan as vk

                vk.vkDestroyInstance(instance, None)
            except Exception:
                pass


def get_relative_paths(folder_path: str) -> list[str]:
    """All files under *folder_path* as ``/relative/posix`` paths."""
    base_dir = Path(folder_path)
    relative_paths = []
    for item in base_dir.rglob("*"):
        if item.is_file():
            rel_path = item.relative_to(base_dir)
            relative_paths.append(f"/{rel_path.as_posix()}")
    return relative_paths


def launch(args='+set fs_homepath "@/baseq3/mods" +set fs_basepath "@/" +set fs_game "osp" +set com_viewlog "0"', args2='', force_ogl=False):
    """Launch Quake 3 with the configured engine (Vulkan preferred).

    ``args``/``args2`` may contain ``@`` = project root (parent of the
    current ``engines/`` directory).  Returns True if the process was
    spawned, False if no usable engine binary exists.
    """
    vk_engine, ogl_engine = None, None
    path = os.getcwd()
    parent = os.path.dirname(path)
    args, args2 = args.replace("@", parent), (args2 or "").replace("@", parent)

    engine_file = _find_file("./engine.txt", ENGINES_DIR / "engine.txt")
    if not os.path.exists(engine_file):
        return False
    with open(engine_file) as f:
        engine_conf = f.read().rstrip().split("\n")
    if len(engine_conf) >= 2:
        vk_engine, ogl_engine = engine_conf[0], engine_conf[1]
    elif len(engine_conf) == 1:
        ogl_engine = engine_conf[0]

    vk_ok = bool(vk_engine) and os.path.exists(vk_engine)
    ogl_ok = bool(ogl_engine) and os.path.exists(ogl_engine)
    if not vk_ok and not ogl_ok:
        return False

    if not force_ogl and vk_ok and check_vulkan_support():
        engine = vk_engine
    elif ogl_ok:
        engine = ogl_engine
    else:
        engine = vk_engine

    if c_info.s_data == "linux":
        try:
            os.chmod(engine, 0o755)
        except OSError:
            pass

    cmd = [engine] + shlex.split(args) + shlex.split(args2)
    subprocess.Popen(cmd)
    return True


# ---------------------------------------------------------------------------
# Qt helpers (optional at import time)
# ---------------------------------------------------------------------------

try:
    from PyQt6.QtCore import QThread, pyqtSignal, Qt
    from PyQt6.QtWidgets import QDialog, QLabel, QPushButton, QVBoxLayout

    _HAS_QT = True
except Exception:  # pragma: no cover - headless without PyQt6
    _HAS_QT = False


if _HAS_QT:

    class UpdateWorker(QThread):
        """Run *update_function* in a thread; ``finished`` always fires,
        ``failed(str)`` additionally fires when the function raised."""

        finished = pyqtSignal()
        failed = pyqtSignal(str)

        def __init__(self, update_function, parent=None):
            super().__init__(parent)
            self.update_function = update_function

        def run(self):
            try:
                self.update_function()
            except Exception as e:  # noqa: BLE001 - reported via signal
                self.failed.emit(f"{type(e).__name__}: {e}")
            finally:
                self.finished.emit()

    class ErrorDialog(QDialog):
        def __init__(self, error, update_function, parent=None):
            super().__init__(parent)
            self.setWindowFlags(Qt.WindowType.FramelessWindowHint)
            self.setWindowTitle("Something wrong!")
            self.setFixedWidth(400)

            self._error_text = QLabel(f"{type(error).__name__}: {error}")
            self._error_text.setWordWrap(True)

            self.button = QPushButton("Updating...")
            self.button.setEnabled(False)

            layout = QVBoxLayout(self)
            layout.addWidget(self._error_text)
            layout.addWidget(self.button)

            self.worker = UpdateWorker(update_function, self)
            self.worker.failed.connect(self._on_failed)
            self.worker.finished.connect(self._on_finished)
            self.worker.start()

        def _on_failed(self, message):
            self._error_text.setText(self._error_text.text() + f"\nUpdate failed: {message}")

        def _on_finished(self):
            self.button.setText("Ok")
            self.button.setEnabled(True)
            self.button.clicked.connect(self.close)
            self.worker.deleteLater()

else:  # pragma: no cover

    class UpdateWorker:  # type: ignore[no-redef]
        def __init__(self, *a, **kw):
            raise RuntimeError("PyQt6 is not available")

    class ErrorDialog:  # type: ignore[no-redef]
        def __init__(self, *a, **kw):
            raise RuntimeError("PyQt6 is not available")


def show_error(text, update_function):
    """Modal error dialog that retries via *update_function* in a thread."""
    import sys

    from PyQt6.QtWidgets import QApplication

    app = QApplication.instance()
    if app is None:
        app = QApplication(sys.argv)
    dialog = ErrorDialog(text, update_function)
    dialog.exec()


def updated():
    import time

    time.sleep(5)
    print("Update complited")


if __name__ == "__main__":
    try:
        raise ValueError("Something went wrong!")
    except Exception as error:
        show_error(error, updated)
