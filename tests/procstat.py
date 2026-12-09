#!/usr/bin/env python3
"""CPU time and wake-ups of processes over an interval.

    procstat.py SECONDS PID[:LABEL]...

Prints one line per process: CPU percent of one core and context switches
per second (voluntary + involuntary, all threads), which is what a still
screen should keep near zero.
"""
import os
import sys
import time


def sample(pid):
    ticks = 0
    switches = 0
    try:
        with open(f"/proc/{pid}/stat") as handle:
            fields = handle.read().rsplit(")", 1)[1].split()
            ticks = int(fields[11]) + int(fields[12])
    except (FileNotFoundError, ProcessLookupError):
        return None
    # Process-wide totals (live and exited threads) are in the main status.
    try:
        with open(f"/proc/{pid}/status") as handle:
            for line in handle:
                if line.startswith(("voluntary_ctxt_switches", "nonvoluntary_ctxt_switches")):
                    switches += int(line.split()[1])
    except (FileNotFoundError, ProcessLookupError):
        return None
    for task in os.listdir(f"/proc/{pid}/task") if os.path.isdir(f"/proc/{pid}/task") else []:
        if task == str(pid):
            continue
        try:
            with open(f"/proc/{pid}/task/{task}/status") as handle:
                for line in handle:
                    if line.startswith(("voluntary_ctxt_switches", "nonvoluntary_ctxt_switches")):
                        switches += int(line.split()[1])
        except (FileNotFoundError, ProcessLookupError):
            pass
    return ticks, switches


def main():
    seconds = float(sys.argv[1])
    targets = []
    for argument in sys.argv[2:]:
        pid, _, label = argument.partition(":")
        targets.append((int(pid), label or pid))
    hz = os.sysconf("SC_CLK_TCK")
    before = {pid: sample(pid) for pid, _ in targets}
    time.sleep(seconds)
    after = {pid: sample(pid) for pid, _ in targets}
    for pid, label in targets:
        if before[pid] is None or after[pid] is None:
            print(f"{label}: gone")
            continue
        cpu = (after[pid][0] - before[pid][0]) / hz / seconds * 100
        wakeups = (after[pid][1] - before[pid][1]) / seconds
        print(f"{label}: cpu={cpu:.2f}% wakeups={wakeups:.2f}/s")


if __name__ == "__main__":
    main()
