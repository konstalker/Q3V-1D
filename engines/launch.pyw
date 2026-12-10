"""Launcher entry point.

All background work (modlist fetch, update check, autoupdate) runs on
the TaskManager's QThreadPool and reports back via Qt signals -- see
gui_tools.MainWindow.check_updates_async / start_update.
"""

if __name__ == "__main__":
    try:
        import sys

        from PyQt6.QtWidgets import QApplication
        from PyQt6.QtGui import QFontDatabase

        from gui_tools import DARK_STYLE, MainWindow

        app = QApplication(sys.argv)
        app.setStyleSheet(DARK_STYLE)
        window = MainWindow()

        font_id = QFontDatabase.addApplicationFont("./ui/FiraCode-Regular.ttf")
        if font_id == -1:
            print("Ошибка: не удалось загрузить шрифт :/fonts/MyFont.ttf")
            family = "Arial"
        else:
            family = QFontDatabase.applicationFontFamilies(font_id)[0]
        window.terminal.set_font(family)

        window.show()

        if len(sys.argv) >= 2 and sys.argv[1] == 'upd':
            window.open_terminal()
            window.start_update()

        window.check_updates_async()
        sys.exit(app.exec())

    except Exception as error:
        from base_methods import show_error
        from upd_tools import update

        message = f"{type(error).__name__}: {error}"
        show_error(message, lambda: update("scripts"))
