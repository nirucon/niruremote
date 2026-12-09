//! Test helper: hold the pointer and keyboard grabs like an application
//! with an open menu, for the lock-on-detach tests (tests/e2e-desktop.sh).
//!
//!   hold_grab popup   a mapped popup-menu window holds the grabs (NIRULOCK
//!                     0.39.2 breaks this by unmapping it)
//!   hold_grab root    the root window holds them and Escape is ignored
//!                     (cannot be broken: the lock must fail closed)
//!   hold_grab probe   only report whether another client holds the pointer
//!                     ("free" or "grabbed") and exit
//!
//! Prints "grabbed" when both grabs are held, then waits until killed.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::wrapper::ConnectionExt as _;

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "root".into());
    let (c, screen) = x11rb::connect(None).expect("cannot open the display");
    let root = c.setup().roots[screen].root;
    if mode == "probe" {
        let status = c
            .grab_pointer(
                false,
                root,
                EventMask::NO_EVENT,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        let _ = c.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = c.flush();
        println!(
            "{}",
            if status == GrabStatus::SUCCESS {
                "free"
            } else {
                "grabbed"
            }
        );
        return;
    }
    let target = if mode == "popup" {
        let atom = |n: &[u8]| c.intern_atom(false, n).unwrap().reply().unwrap().atom;
        let popup = c.generate_id().unwrap();
        c.create_window(
            0,
            popup,
            root,
            60,
            60,
            220,
            260,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(0x2266aa),
        )
        .unwrap();
        c.change_property32(
            PropMode::REPLACE,
            popup,
            atom(b"_NET_WM_WINDOW_TYPE"),
            AtomEnum::ATOM,
            &[atom(b"_NET_WM_WINDOW_TYPE_POPUP_MENU")],
        )
        .unwrap();
        c.map_window(popup).unwrap();
        c.sync().unwrap();
        while c
            .get_window_attributes(popup)
            .unwrap()
            .reply()
            .unwrap()
            .map_state
            != MapState::VIEWABLE
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        popup
    } else {
        root
    };
    for _ in 0..100 {
        let pointer = c
            .grab_pointer(
                false,
                target,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        let keyboard = c
            .grab_keyboard(
                false,
                target,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        if pointer == GrabStatus::SUCCESS && keyboard == GrabStatus::SUCCESS {
            println!("grabbed");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    c.flush().unwrap();
    // Keep the connection (and so the grabs) until killed; events are read
    // and ignored, Escape included.
    loop {
        if c.wait_for_event().is_err() {
            break;
        }
    }
}
