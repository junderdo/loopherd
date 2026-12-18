"""Runs install.ps1 for scripts/install-test as `irm <url> | iex` does.

Usage: install-test-windows.py <piped|pty> <install.ps1 url> <log> <exit code file>

piped starts Windows PowerShell on a console of its own that no window shows,
with stdin from NUL, so nobody answers; pty starts it on a pseudoconsole (pywinpty's ConPTY) and presses Enter
every second, so each question takes its default.
"""

import subprocess
import sys
import threading
import time

LIMIT = 15 * 60


def powershell(url):
    return ["powershell.exe", "-NoProfile", "-Command", f"irm '{url}' | iex"]


def piped(url, log):
    with open(log, "wb") as out:
        child = subprocess.Popen(
            powershell(url),
            stdin=subprocess.DEVNULL,
            stdout=out,
            stderr=subprocess.STDOUT,
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
        try:
            return child.wait(timeout=LIMIT)
        except subprocess.TimeoutExpired:
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(child.pid)])
            print(f"install-test: install.ps1 still ran after {LIMIT}s", file=sys.stderr)
            return 124


def pty(url, log):
    from winpty import PtyProcess

    # Wide, so the console wraps none of the lines the checks look for.
    child = PtyProcess.spawn(powershell(url), dimensions=(500, 400))
    with open(log, "w", encoding="utf-8") as out:

        def copy_out():
            while True:
                try:
                    said = child.read(4096)
                except EOFError:
                    return
                if not said:
                    time.sleep(0.05)
                    continue
                out.write(said)
                sys.stdout.write(said)
                sys.stdout.flush()

        reader = threading.Thread(target=copy_out, daemon=True)
        reader.start()
        start = time.monotonic()
        while child.isalive():
            if time.monotonic() - start > LIMIT:
                child.terminate(force=True)
                print(f"install-test: install.ps1 still ran after {LIMIT}s", file=sys.stderr)
                return 124
            try:
                child.write("\r")
            except Exception:
                break
            time.sleep(1)
        reader.join(timeout=10)
    child.wait()
    return child.exitstatus


def main():
    # A pipe takes the ANSI code page, which can't encode the splash's block characters.
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    mode, url, log, code_file = sys.argv[1:]
    code = piped(url, log) if mode == "piped" else pty(url, log)
    if mode == "piped":
        with open(log, encoding="utf-8", errors="replace") as said:
            sys.stdout.write(said.read())
    with open(code_file, "w") as out:
        out.write(f"{code}\n")


main()
