"""First-launch entry point: bootstrap base files + mods in the background.

The whole bootstrap (base.dconf assets, then autoupdate with parallel
prefetch) is one TaskManager task; the modlist it needs is fetched
single-flight by the service layer, so there is no race between
"download the modlist" and "download everything else" like the old
pair of competing QThreads had.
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
        window.open_terminal()
        window.start_first_launch()
        sys.exit(app.exec())

    except Exception as error:
        from base_methods import show_error
        from upd_tools import update

        message = f"""{type(error).__name__}: {error}
If after restart you see this message, write me (t.me/konstalker)
    """
        show_error(message, lambda: update("scripts"))
