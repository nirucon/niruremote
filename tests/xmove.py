#!/usr/bin/env python3
"""Move an X window back and forth at about 30 moves per second.

    xmove.py WINDOW_ID SECONDS

Uses libX11 through ctypes (no extra Python packages); DISPLAY selects the
server. Used by e2e-ssh.sh as the "moving window" workload.
"""
import ctypes
import sys
import time

x11 = ctypes.CDLL("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XMoveWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int]
x11.XFlush.argtypes = [ctypes.c_void_p]

display = x11.XOpenDisplay(None)
if not display:
    sys.exit("cannot open display")
window = int(sys.argv[1], 0)
end = time.monotonic() + float(sys.argv[2])
x, dx = 100, 12
while time.monotonic() < end:
    x += dx
    if x > 1100 or x < 50:
        dx = -dx
    x11.XMoveWindow(display, window, x, 150)
    x11.XFlush(display)
    time.sleep(1 / 30)
