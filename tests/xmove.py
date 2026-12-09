#!/usr/bin/env python3
"""Move an X window back and forth at about 30 moves per second.

    xmove.py WINDOW_ID|new SECONDS

With `new` it creates its own 600x400 override-redirect window (a light background with a
grid of dark bars, like text) and moves that. Uses libX11 through ctypes (no
extra Python packages); DISPLAY selects the server. This is the "moving
window" workload of the end-to-end tests.
"""
import ctypes
import sys
import time

x11 = ctypes.CDLL("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XMoveWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int]
x11.XFlush.argtypes = [ctypes.c_void_p]
x11.XDefaultRootWindow.restype = ctypes.c_ulong
x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x11.XCreateSimpleWindow.restype = ctypes.c_ulong
x11.XCreateSimpleWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
                                    ctypes.c_uint, ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong,
                                    ctypes.c_ulong]
x11.XMapRaised.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
x11.XCreateGC.restype = ctypes.c_void_p
x11.XCreateGC.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_void_p]
x11.XSetForeground.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_ulong]
x11.XFillRectangle.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_int,
                               ctypes.c_int, ctypes.c_uint, ctypes.c_uint]
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]


class SetWindowAttributes(ctypes.Structure):
    _fields_ = [
        ("background_pixmap", ctypes.c_ulong), ("background_pixel", ctypes.c_ulong),
        ("border_pixmap", ctypes.c_ulong), ("border_pixel", ctypes.c_ulong),
        ("bit_gravity", ctypes.c_int), ("win_gravity", ctypes.c_int),
        ("backing_store", ctypes.c_int), ("backing_planes", ctypes.c_ulong),
        ("backing_pixel", ctypes.c_ulong), ("save_under", ctypes.c_int),
        ("event_mask", ctypes.c_long), ("do_not_propagate_mask", ctypes.c_long),
        ("override_redirect", ctypes.c_int), ("colormap", ctypes.c_ulong),
        ("cursor", ctypes.c_ulong),
    ]


x11.XChangeWindowAttributes.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong,
                                        ctypes.POINTER(SetWindowAttributes)]
CW_OVERRIDE_REDIRECT = 1 << 9

display = x11.XOpenDisplay(None)
if not display:
    sys.exit("cannot open display")


def draw(window):
    gc = x11.XCreateGC(display, window, 0, None)
    x11.XSetForeground(display, gc, 0x202020)
    for row in range(20):
        for col in range(0, 560, 9):
            if (row * 7 + col) % 5:
                x11.XFillRectangle(display, window, gc, 20 + col, 20 + row * 18, 6, 10)
    x11.XFlush(display)


if sys.argv[1] == "new":
    root = x11.XDefaultRootWindow(display)
    window = x11.XCreateSimpleWindow(display, root, 100, 150, 600, 400, 0, 0, 0xf0f0e8)
    # Override-redirect: a tiling window manager must not place it.
    attributes = SetWindowAttributes(override_redirect=1)
    x11.XChangeWindowAttributes(display, window, CW_OVERRIDE_REDIRECT, ctypes.byref(attributes))
    x11.XMapRaised(display, window)
    x11.XSync(display, 0)
    time.sleep(0.3)
    draw(window)
else:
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
