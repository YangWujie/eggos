#!/usr/bin/env python3

#
# python script that tests xv6 without having to boot it and type to its shell
#
# ./test-xv6.py usertests  (runs usertests)
# ./test-xv6.py -q usertests (runs the quick tests of usertests)
# ./test-xv6.py crash  (runs the crash tests)
# ./test-xv6.py log (runs the log crash test)
# ./test-xv6.py console (runs console line-editing and ^P procdump checks)
# ./test-xv6.py grind (runs a bounded grind stress test)

import argparse, os, inspect, re, select, signal, subprocess, sys, time
from subprocess import run

sys.stdout.reconfigure(line_buffering=True)

parser = argparse.ArgumentParser()
parser.add_argument('testrex', help="test name or regular expression")
parser.add_argument("-q", action='store_true', help="usertests quick")
args = parser.parse_args()

class QEMU(object):

    def __init__(self, reset=False):
        if reset:
            self.build_xv6()
            self.reset_fs()
        q = ["make", "qemu"]
        self.proc = subprocess.Popen(q, stdin=subprocess.PIPE,
                                      stdout=subprocess.PIPE,
                                      stderr=subprocess.STDOUT,
                                      start_new_session=True)
        self.pgid = self.proc.pid
        self.cleaned_up = False
        os.set_blocking(self.proc.stdout.fileno(), False)
        self.output = ""
        self.outbytes = bytearray()
        self.reported = 0
        self.wait_for_prompt()

    def wait_for_prompt(self, timeout=30):
        deadline = time.time() + timeout
        while not self.output.endswith("$ "):
            self.read()
            if self.output.endswith("$ "):
                return
            if self.proc.poll() is not None:
                self.fatal("qemu exited before shell prompt")
            if time.time() >= deadline:
                self.fatal("shell prompt timeout")
            select.select([self.proc.stdout], [], [], 0.05)

    def reset_fs(self):
        try:
            run(["rm", "-f", "fs.img"], check=True)
            run(["make", "fs.img"], check=True)
        except subprocess.CalledProcessError as e:
            print(f"Command failed with exit code {e.returncode}")
            sys.exit(e.returncode or 1)

    def build_xv6(self):
        try:
            run(["make", "kernel/kernel"], check=True)
        except subprocess.CalledProcessError as e:
            print(f"Command failed with exit code {e.returncode}")
            sys.exit(e.returncode or 1)

    def save_output(self):
      try:
        with open("test-xv6.out", "w") as f:
            f.write(self.output)
            f.close()
      except OSError as e:
        print("Provided a bad results path. Error:", e)     
        
    def cmd(self, c):
        if isinstance(c, str):
            c = c.encode('utf-8')
        self.proc.stdin.write(c)
        self.proc.stdin.flush()
        
    def _signal_group(self, sig):
        try:
            os.killpg(self.pgid, sig)
        except ProcessLookupError:
            pass

    def crash(self):
        if self.cleaned_up:
            return
        print("kill", self.proc.pid)
        self._signal_group(signal.SIGKILL)
        self.proc.wait()
        self.cleaned_up = True

    def stop(self):
        if self.cleaned_up:
            return
        self.cleaned_up = True
        self._signal_group(signal.SIGTERM)
        if self.proc.poll() is None:
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self._signal_group(signal.SIGKILL)
                self.proc.wait()

    def fatal(self, message):
        print(f"FAIL: {message}")
        self.save_output()
        self.stop()
        sys.exit(1)

    def check_panic(self):
        for line in self.output.splitlines():
            # Match anywhere in a line: tests and grind emit progress without
            # trailing newlines, so panic text can be concatenated onto a line.
            # Expected usertrap diagnostics use "scause 0x..." (with a space),
            # so they do not match "scause=".
            if "panic:" in line or "scause=" in line:
                print(line)
                self.fatal("kernel panic")

    def read(self):
        while True:
            try:
                buf = os.read(self.proc.stdout.fileno(), 4096)
            except BlockingIOError:
                break
            if len(buf) == 0:  # qemu exited
                break
            self.outbytes.extend(buf)
        self.output = self.outbytes.decode("utf-8", "replace")
        self.check_panic()

    def lines(self):
        return self.output.splitlines()

    def error(self, *regexps):
        print("FAIL: match failed", regexps)
        self.save_output()
        self.stop()
        sys.exit(1)

    def match(self, *regexps, exit=True):
        found = False
        for line in self.lines():
            if any(re.match(r, line) for r in regexps):
                print(line)
                found = True
        if not found and exit:
            self.error(*regexps)
        return found

    # Print the lines matching regexp that have arrived since the last
    # call.  A trailing partial line is left for the next call, so that
    # each line is printed once, after all of it has been read.
    def progress(self, regexp):
        end = self.output.rfind("\n") + 1
        if end <= self.reported:
            return
        for line in self.output[self.reported:end].splitlines():
            if re.match(regexp, line):
                print(line)
        self.reported = end

    def monitor(self, *regexps, progress="", timeout):
        deadline = time.time() + timeout
        while True:
            time.sleep(0.2)
            timeleft = deadline - time.time()
            if timeleft < 0:
                self.error(*regexps)
            self.read()
            if progress:
                self.progress(progress)
            if self.proc.poll() is not None:
                self.fatal("qemu exited unexpectedly")
            if self.match(*regexps, exit=False):
                return

    def monitor_all(self, *regexps, timeout=30):
        deadline = time.time() + timeout
        while True:
            time.sleep(0.1)
            if time.time() > deadline:
                self.error(*regexps)
            self.read()
            if self.proc.poll() is not None:
                self.fatal("qemu exited unexpectedly")
            lines = self.lines()
            if all(any(re.match(r, line) for line in lines) for r in regexps):
                for line in lines:
                    if any(re.match(r, line) for r in regexps):
                        print(line)
                return

def crash_log():
    q = QEMU(True)
    q.cmd("logstress f0 f1 f2 f3 f4 f5\n")
    time.sleep(2)
    q.crash()
    q.stop()

def recover_log():
    q = QEMU()
    ok = q.match('^recovering', exit=False)
    if ok:
        q.cmd("ls\n")
        q.monitor('f5', timeout=30)
    q.stop()
    return ok

def forphan():
    q = QEMU(True)
    q.cmd("forphan\n")
    q.monitor('wait', timeout=30)
    q.crash()
    q.stop()

def dorphan():
    q = QEMU(True)
    q.cmd("dorphan\n")
    q.monitor('wait', timeout=30)
    q.crash()
    q.stop()

def recover_orphan():
    q = QEMU()
    q.monitor('^ireclaim', timeout=30)
    q.stop()

def test_log():
    print("Test recovery of log")
    for i in range(20):
        crash_log()
        ok = recover_log()
        if ok:
            print("OK")
            return
        print("log attempt ", i+1)
    print("FAIL")
    sys.exit(1)
    
def test_forphan():
    print("Test recovery of an orphaned file")
    forphan()
    recover_orphan()
    print("OK")

def test_dorphan():
    print("Test recovery of an orphaned file")
    dorphan()
    recover_orphan()
    print("OK")

def test_console():
    print("Test console line editing and procdump")
    q = QEMU(True)
    state = r"(?:sleep|runble|run|zombie)"
    q.cmd(b"\x10")
    q.monitor_all(
        rf"^\d+\s+{state}\s+init\b",
        rf"^\d+\s+{state}\s+sh\b",
        timeout=30,
    )
    q.cmd("echo alive\n")
    q.monitor(r"^alive\s*$", timeout=30)
    q.wait_for_prompt()
    # Backspace deletes the extra 'x' before the line is submitted.
    q.cmd(b"echo editex\x7fd\n")
    q.monitor(r"^edited\s*$", timeout=30)
    q.wait_for_prompt()
    # ^U clears the pending line before the new command is entered.
    q.cmd(b"junk\x15echo cleared\n")
    q.monitor(r"^cleared\s*$", timeout=30)
    q.stop()
    print("OK")


def test_grind():
    print("Run grind stress")
    duration = float(os.environ.get("GRIND_SECONDS", "15"))
    q = QEMU(True)
    start = len(q.output)
    q.cmd("grind\n")
    started = time.time()
    deadline = started + duration + 15.0
    while True:
        time.sleep(0.25)
        q.read()
        if q.proc.poll() is not None:
            q.fatal("qemu exited during grind")
        tail = q.output[start:]
        if "grind:" in tail or "$ " in tail:
            q.fatal("grind exited early")
        progress = "A" in tail or "B" in tail
        now = time.time()
        if progress and now - started >= duration:
            break
        if now >= deadline:
            if not progress:
                q.fatal("grind produced no progress output")
            q.fatal("grind did not stop in time")
    q.stop()
    print("OK")


def test_crash():
    test_log()
    test_forphan()
    test_dorphan()

def test_usertests(test=""):
    timeout = 600
    opt = ""
    if args.q:
        opt = " -q"
        timeout = 300
    elif test != "":
        opt += " " + test
    q = QEMU(True)
    q.cmd("usertests" + opt + "\n")
    q.monitor('^ALL TESTS PASSED', progress='test', timeout=timeout)
    q.stop()

def main():
    print(args)
    rex = r'%s' % args.testrex
    funcs = [(obj,name) for name,obj in inspect.getmembers(sys.modules[__name__]) 
                     if (inspect.isfunction(obj) and 
                         name.startswith('test'))]
    none = True
    for (f,n) in funcs:
        if re.search(rex, n):
            none = False
            f()
    if none:
        test_usertests(test=args.testrex)

main()
