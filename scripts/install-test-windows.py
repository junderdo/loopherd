"""Runs install.ps1 for scripts/install-test as `irm <url> | iex` does.

Usage: install-test-windows.py <piped|pty> <install.ps1 url> <log> <exit code file>

piped starts Windows PowerShell on a console of its own that no window shows,
with stdin from NUL, so nobody answers; pty starts it on a pseudoconsole (pywinpty's ConPTY) and presses Enter
every second, so each question takes its default. Either way the output is
printed once install.ps1 ends: echoing ConPTY's repaints live slows the reader.
"""

import subprocess
import sys
import threading
import time
import traceback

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

    # Wide, so the console wraps none of the lines the checks look for, but short: the
    # splash repaints every cell each frame, and a tall screen leaves the reader far behind.
    child = PtyProcess.spawn(powershell(url), dimensions=(50, 400))
    failed = []
    with open(log, "w", encoding="utf-8") as out:

        def copy_out():
            try:
                while True:
                    try:
                        said = child.read(65536)
                    except EOFError:
                        return
                    # pywinpty sends this filler on an empty read, and it can land mid-line.
                    out.write(said.replace("0011Ignore", ""))
            except Exception:
                failed.append(traceback.format_exc())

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
        # The output can trail the exit by a long way, so read it to the end before closing the log.
        reader.join(timeout=max(LIMIT - (time.monotonic() - start), 60))
        if reader.is_alive():
            print("install-test: the pty's output never ended", file=sys.stderr)
            return 124
    if failed:
        print(f"install-test: reading the pty failed:\n{failed[0]}", file=sys.stderr)
        return 125
    child.wait()
    return child.exitstatus


def main():
    # A pipe takes the ANSI code page, which can't encode the splash's block characters.
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    mode, url, log, code_file = sys.argv[1:]
    code = piped(url, log) if mode == "piped" else pty(url, log)
    with open(log, encoding="utf-8", errors="replace") as said:
        sys.stdout.write(said.read())
    with open(code_file, "w") as out:
        out.write(f"{code}\n")


main()
