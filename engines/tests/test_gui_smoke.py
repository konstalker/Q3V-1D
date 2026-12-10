"""Offscreen GUI smoke test: MainWindow constructs, upd_status wiring is
idempotent (single clicked-connection), TaskManager delivers results.

Run with:  QT_QPA_PLATFORM=offscreen ./python/setup_python.sh -m unittest tests.test_gui_smoke
"""

import os
import sys
import unittest

os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
os.chdir(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))


class TestGuiSmoke(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        from PyQt6.QtWidgets import QApplication

        cls.app = QApplication.instance() or QApplication(sys.argv)
        from gui_tools import MainWindow

        cls.window = MainWindow()

    @classmethod
    def tearDownClass(cls):
        cls.window.task_manager.cancel_all()
        cls.window.task_manager.wait_for_done(2000)
        cls.window.close()
        cls.app.processEvents()

    def test_initial_state_checking(self):
        self.assertEqual(self.window.pushButton.text(), "Checking...")
        self.assertFalse(self.window.pushButton.isEnabled())

    def test_upd_status_idempotent(self):
        w = self.window
        w.upd_status(False, {})
        self.assertEqual(w.pushButton.text(), "Launch")
        self.assertTrue(w.pushButton.isEnabled())
        w.upd_status(True, {})
        self.assertEqual(w.pushButton.text(), "Update")
        w.upd_status(False, {})
        self.assertEqual(w.pushButton.text(), "Launch")
        # Clicking in Launch state must not raise (no engine installed in
        # the test env -> launch() returns False -> warning toast).
        w.pushButton.click()
        self.app.processEvents()

    def test_terminal_progress_bar(self):
        term = self.window.terminal
        term.clear_progress()
        term.set_progress(50, "job")
        self.app.processEvents()
        text = term.toPlainText()
        self.assertIn("[##########          ] 50% job", text)

        # Redraw replaces the same line (no stacking of bar lines).
        term.set_progress(75, "job")
        self.app.processEvents()
        text = term.toPlainText()
        self.assertNotIn("50%", text)
        self.assertIn("75% job", text)

        # A log line goes above the bar; the bar is redrawn below it.
        term.write("hello log\n")
        self.app.processEvents()
        text = term.toPlainText()
        self.assertIn("hello log", text)
        self.assertIn("75% job", text)
        self.assertLess(text.index("hello log"), text.rindex("75% job"))

        # Indeterminate renders --% and finish leaves a 100% done line.
        term.set_progress(-1, "job")
        self.app.processEvents()
        self.assertIn("--% job", term.toPlainText())
        term.clear_progress(final_text=term.bar_text(100, "job") + " done")
        self.app.processEvents()
        text = term.toPlainText()
        self.assertIn("100% job done", text)
        self.assertNotIn("--%", text)

    def test_task_manager_result_delivery(self):
        from PyQt6.QtCore import QEventLoop, QTimer

        results = {}

        def on_finished(task_id, ok, error, result):
            results[task_id] = (ok, error, result)

        self.window.task_manager.task_finished.connect(on_finished)

        def fn(progress_cb, cancel_event, log_cb):
            log_cb("hello from worker")
            progress_cb(1, 2)
            return 42

        task_id = self.window.task_manager.submit("smoke", fn)
        loop = QEventLoop()
        QTimer.singleShot(5000, loop.quit)
        self.window.task_manager.task_finished.connect(
            lambda *_a: loop.quit()
        )
        loop.exec()
        self.assertIn(task_id, results)
        ok, error, result = results[task_id]
        self.assertTrue(ok)
        self.assertEqual(result, 42)


if __name__ == "__main__":
    unittest.main()
