//! Screen capture behind a small trait, so a Wayland (PipeWire/portal)
//! backend can be added later. The X11 backend:
//!
//! - DAMAGE (report level non-empty) tells us *that* something changed; one
//!   event per idle-to-busy change, nothing at all on a still screen;
//! - DamageSubtract + XFixes FetchRegion tell us *where*, when we are ready
//!   to send the next frame (so bursts of damage cost one round trip);
//! - MIT-SHM GetImage copies only the damaged rectangles into our frame;
//! - XFixes cursor events give the cursor shape (sent once per shape) and
//!   XInput 2 raw motion tells us the pointer moved, so the pointer position
//!   is only asked for when it changes. The cursor is never part of the
//!   picture: the viewer draws it.

use crate::proto::{CursorShape, MonitorInfo, Rect};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xinput;
use x11rb::protocol::xproto::{self, ConnectionExt as _, ImageFormat};
use x11rb::rust_connection::RustConnection;

#[derive(Default, Debug, Clone, Copy)]
pub struct Events {
    pub damage: bool,
    pub cursor_shape: bool,
    pub pointer_moved: bool,
    pub screen_changed: bool,
}

pub trait Capture {
    /// Size of the captured region.
    fn size(&self) -> (u32, u32);
    /// File descriptor that becomes readable when events arrive.
    fn fd(&self) -> RawFd;
    /// Read pending events without blocking.
    fn poll_events(&mut self) -> Result<Events, String>;
    /// Where the screen changed since the last call, in region pixels.
    fn take_damage(&mut self) -> Result<Vec<Rect>, String>;
    /// Copy these rectangles from the screen into the frame.
    fn grab(&mut self, rects: &[Rect]) -> Result<(), String>;
    /// The frame (BGRx) and its stride in bytes.
    fn frame(&self) -> (&[u8], usize);
    fn cursor_shape(&mut self) -> Result<Option<CursorShape>, String>;
    /// Pointer position in region pixels, and whether it is inside.
    fn pointer(&mut self) -> Result<(i32, i32, bool), String>;
    fn monitors(&self) -> Vec<MonitorInfo>;
    /// Offset of the region on the root window.
    fn origin(&self) -> (i32, i32);
}

struct ShmBuffer {
    seg: shm::Seg,
    addr: *mut u8,
    size: usize,
}

impl ShmBuffer {
    fn new(conn: &RustConnection, size: usize) -> Result<ShmBuffer, String> {
        let name = c"niruremote-capture";
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(format!("memfd: {}", std::io::Error::last_os_error()));
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ftruncate(fd, size as libc::off_t) } != 0 {
            return Err(format!("ftruncate: {}", std::io::Error::last_os_error()));
        }
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(format!("mmap: {}", std::io::Error::last_os_error()));
        }
        let seg = conn.generate_id().map_err(|error| error.to_string())?;
        conn.shm_attach_fd(seg, owned, false)
            .map_err(|error| error.to_string())?
            .check()
            .map_err(|error| format!("MIT-SHM attach: {error}"))?;
        Ok(ShmBuffer {
            seg,
            addr: addr.cast(),
            size,
        })
    }

    fn slice(&self, length: usize) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.addr, length.min(self.size)) }
    }

    fn release(&mut self, conn: &RustConnection) {
        let _ = conn.shm_detach(self.seg);
        unsafe {
            libc::munmap(self.addr.cast(), self.size);
        }
    }
}

pub struct X11Capture {
    conn: RustConnection,
    root: xproto::Window,
    damage: damage::Damage,
    region: xfixes::Region,
    shm: ShmBuffer,
    /// Captured area on the root window.
    area: Rect,
    origin: (i32, i32),
    frame: Vec<u8>,
    stride: usize,
    monitors: Vec<MonitorInfo>,
    last_cursor_serial: u32,
    damage_event: u8,
    xfixes_event: u8,
    randr_event: u8,
    xinput_opcode: u8,
}

/// Which part of the screen to stream: `None`/`all` for everything, or a
/// monitor index or name.
pub fn pick_area(
    monitors: &[MonitorInfo],
    root: (u32, u32),
    wanted: Option<&str>,
) -> Result<Rect, String> {
    let all = Rect::new(0, 0, root.0, root.1);
    let Some(wanted) = wanted.filter(|value| !value.is_empty() && *value != "all") else {
        return Ok(all);
    };
    let found = if let Ok(index) = wanted.parse::<usize>() {
        monitors.get(index)
    } else if wanted == "primary" {
        monitors
            .iter()
            .find(|monitor| monitor.primary)
            .or(monitors.first())
    } else {
        monitors.iter().find(|monitor| monitor.name == wanted)
    };
    let monitor = found.ok_or_else(|| format!("no monitor {wanted}"))?;
    let rect = Rect::new(
        monitor.x.max(0) as u32,
        monitor.y.max(0) as u32,
        monitor.width,
        monitor.height,
    );
    rect.intersect(&all)
        .ok_or_else(|| format!("monitor {wanted} is outside the screen"))
}

impl X11Capture {
    /// Connect to `display` (with `XAUTHORITY` from the environment) and
    /// prepare capture of `monitor`.
    pub fn open(display: &str, monitor: Option<&str>) -> Result<X11Capture, String> {
        let (conn, screen) =
            x11rb::connect(Some(display)).map_err(|error| format!("X11 {display}: {error}"))?;
        let root = conn.setup().roots[screen].root;
        let depth = conn.setup().roots[screen].root_depth;
        if depth != 24 && depth != 32 {
            return Err(format!("unsupported screen depth {depth}"));
        }
        let need = |name: &'static str| -> Result<u8, String> {
            conn.extension_information(name)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("the X server has no {name} extension"))
                .map(|info| info.first_event)
        };
        let damage_event = need(damage::X11_EXTENSION_NAME)?;
        let xfixes_event = need(xfixes::X11_EXTENSION_NAME)?;
        need(shm::X11_EXTENSION_NAME)?;
        let randr_event = need(randr::X11_EXTENSION_NAME).unwrap_or(0);
        conn.damage_query_version(1, 1)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        conn.xfixes_query_version(5, 0)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;

        let geometry = conn
            .get_geometry(root)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        let monitors = read_monitors(&conn, root);
        let area = pick_area(
            &monitors,
            (geometry.width as u32, geometry.height as u32),
            monitor,
        )?;

        let damage = conn.generate_id().map_err(|error| error.to_string())?;
        conn.damage_create(damage, root, damage::ReportLevel::NON_EMPTY)
            .map_err(|error| error.to_string())?;
        let region = conn.generate_id().map_err(|error| error.to_string())?;
        conn.xfixes_create_region(region, &[])
            .map_err(|error| error.to_string())?;
        conn.xfixes_select_cursor_input(root, xfixes::CursorNotifyMask::DISPLAY_CURSOR)
            .map_err(|error| error.to_string())?;
        if randr_event != 0 {
            let _ = conn.randr_select_input(root, randr::NotifyMask::SCREEN_CHANGE);
        }
        // XInput 2 raw motion: pointer moves wherever the pointer is.
        let mut xinput_opcode = 0;
        if let Ok(Some(info)) = conn.extension_information(xinput::X11_EXTENSION_NAME) {
            let version = xinput::xi_query_version(&conn, 2, 0)
                .ok()
                .and_then(|cookie| cookie.reply().ok());
            if version.is_some_and(|reply| reply.major_version >= 2) {
                let mask = xinput::EventMask {
                    deviceid: 1, // XIAllMasterDevices
                    mask: vec![xinput::XIEventMask::RAW_MOTION],
                };
                if xinput::xi_select_events(&conn, root, &[mask]).is_ok() {
                    xinput_opcode = info.major_opcode;
                }
            }
        }

        let stride = area.w as usize * 4;
        let shm = ShmBuffer::new(&conn, stride * area.h as usize)?;
        let mut capture = X11Capture {
            frame: vec![0; stride * area.h as usize],
            stride,
            conn,
            root,
            damage,
            region,
            shm,
            origin: (area.x as i32, area.y as i32),
            area,
            monitors,
            last_cursor_serial: 0,
            damage_event,
            xfixes_event,
            randr_event,
            xinput_opcode,
        };
        // Start from a full picture and an empty damage record.
        capture.take_damage()?;
        capture.grab(&[Rect::new(0, 0, area.w, area.h)])?;
        Ok(capture)
    }

    pub fn connection(&self) -> &RustConnection {
        &self.conn
    }
}

/// The RandR monitor names of `display` (`XAUTHORITY` from the
/// environment), in the order `--monitor N` counts them.
pub fn monitor_names(display: &str) -> Vec<String> {
    let Ok((conn, screen)) = x11rb::connect(Some(display)) else {
        return Vec::new();
    };
    let root = conn.setup().roots[screen].root;
    read_monitors(&conn, root)
        .into_iter()
        .map(|monitor| monitor.name)
        .collect()
}

fn read_monitors(conn: &RustConnection, root: xproto::Window) -> Vec<MonitorInfo> {
    let Ok(cookie) = conn.randr_get_monitors(root, true) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    reply
        .monitors
        .iter()
        .map(|monitor| {
            let name = conn
                .get_atom_name(monitor.name)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
                .unwrap_or_default();
            MonitorInfo {
                name,
                x: monitor.x as i32,
                y: monitor.y as i32,
                width: monitor.width as u32,
                height: monitor.height as u32,
                primary: monitor.primary,
            }
        })
        .collect()
}

impl Capture for X11Capture {
    fn size(&self) -> (u32, u32) {
        (self.area.w, self.area.h)
    }

    fn fd(&self) -> RawFd {
        self.conn.stream().as_raw_fd()
    }

    fn poll_events(&mut self) -> Result<Events, String> {
        let mut events = Events::default();
        while let Some(event) = self
            .conn
            .poll_for_event()
            .map_err(|error| error.to_string())?
        {
            match event {
                Event::DamageNotify(_) => events.damage = true,
                Event::XfixesCursorNotify(_) => events.cursor_shape = true,
                Event::XinputRawMotion(_) => events.pointer_moved = true,
                Event::RandrScreenChangeNotify(_) => events.screen_changed = true,
                Event::Error(_) => {}
                _ => {}
            }
        }
        let _ = (
            self.damage_event,
            self.xfixes_event,
            self.randr_event,
            self.xinput_opcode,
        );
        Ok(events)
    }

    fn take_damage(&mut self) -> Result<Vec<Rect>, String> {
        self.conn
            .damage_subtract(self.damage, x11rb::NONE, self.region)
            .map_err(|error| error.to_string())?;
        let reply = self
            .conn
            .xfixes_fetch_region(self.region)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        let mut rects = Vec::with_capacity(reply.rectangles.len());
        for rectangle in reply.rectangles {
            let rect = Rect::new(
                rectangle.x.max(0) as u32,
                rectangle.y.max(0) as u32,
                rectangle.width as u32,
                rectangle.height as u32,
            );
            if let Some(inside) = rect.intersect(&self.area) {
                rects.push(Rect::new(
                    inside.x - self.area.x,
                    inside.y - self.area.y,
                    inside.w,
                    inside.h,
                ));
            }
        }
        Ok(rects)
    }

    fn grab(&mut self, rects: &[Rect]) -> Result<(), String> {
        // Many small rectangles: one request for their bounding box is
        // cheaper than a round trip each.
        let bounds = rects
            .iter()
            .fold(Rect::default(), |acc, rect| acc.union(rect));
        let area: u64 = rects.iter().map(Rect::area).sum();
        let single = [bounds];
        let rects = if rects.len() > 8 || (rects.len() > 1 && area * 2 > bounds.area()) {
            &single[..]
        } else {
            rects
        };
        for rect in rects {
            let Some(rect) = rect.intersect(&Rect::new(0, 0, self.area.w, self.area.h)) else {
                continue;
            };
            let reply = self
                .conn
                .shm_get_image(
                    self.root,
                    (rect.x + self.area.x) as i16,
                    (rect.y + self.area.y) as i16,
                    rect.w as u16,
                    rect.h as u16,
                    !0,
                    ImageFormat::Z_PIXMAP.into(),
                    self.shm.seg,
                    0,
                )
                .map_err(|error| error.to_string())?
                .reply()
                .map_err(|error| format!("MIT-SHM GetImage: {error}"))?;
            let _ = reply;
            let row_bytes = rect.w as usize * 4;
            let source = self.shm.slice(row_bytes * rect.h as usize);
            for row in 0..rect.h as usize {
                let destination = (rect.y as usize + row) * self.stride + rect.x as usize * 4;
                self.frame[destination..destination + row_bytes]
                    .copy_from_slice(&source[row * row_bytes..(row + 1) * row_bytes]);
            }
        }
        Ok(())
    }

    fn frame(&self) -> (&[u8], usize) {
        (&self.frame, self.stride)
    }

    fn cursor_shape(&mut self) -> Result<Option<CursorShape>, String> {
        let cookie = self
            .conn
            .xfixes_get_cursor_image()
            .map_err(|error| error.to_string())?;
        let reply = match cookie.reply() {
            Ok(reply) => reply,
            // Some servers refuse the cursor image (BadAccess, seen on
            // Xorg 21 with the dummy driver while the session starts or a
            // locker grabs). The stream goes on; the viewer keeps the last
            // shape and the next change is tried again.
            Err(x11rb::errors::ReplyError::X11Error(_)) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        if reply.cursor_serial == self.last_cursor_serial {
            return Ok(None);
        }
        self.last_cursor_serial = reply.cursor_serial;
        Ok(Some(CursorShape {
            serial: reply.cursor_serial,
            xhot: reply.xhot,
            yhot: reply.yhot,
            width: reply.width,
            height: reply.height,
            pixels: reply.cursor_image,
        }))
    }

    fn pointer(&mut self) -> Result<(i32, i32, bool), String> {
        let reply = self
            .conn
            .query_pointer(self.root)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        let x = reply.root_x as i32 - self.origin.0;
        let y = reply.root_y as i32 - self.origin.1;
        let inside = reply.same_screen
            && x >= 0
            && y >= 0
            && x < self.area.w as i32
            && y < self.area.h as i32;
        Ok((x, y, inside))
    }

    fn monitors(&self) -> Vec<MonitorInfo> {
        self.monitors.clone()
    }

    fn origin(&self) -> (i32, i32) {
        self.origin
    }
}

impl Drop for X11Capture {
    fn drop(&mut self) {
        self.shm.release(&self.conn);
        let _ = self.conn.damage_destroy(self.damage);
        let _ = self.conn.xfixes_destroy_region(self.region);
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, x: i32, width: u32, primary: bool) -> MonitorInfo {
        MonitorInfo {
            name: name.into(),
            x,
            y: 0,
            width,
            height: 1080,
            primary,
        }
    }

    #[test]
    fn monitor_selection() {
        let monitors = vec![
            monitor("DP-1", 0, 1920, false),
            monitor("HDMI-1", 1920, 2560, true),
        ];
        let root = (4480, 1440);
        assert_eq!(
            pick_area(&monitors, root, None).unwrap(),
            Rect::new(0, 0, 4480, 1440)
        );
        assert_eq!(
            pick_area(&monitors, root, Some("all")).unwrap(),
            Rect::new(0, 0, 4480, 1440)
        );
        assert_eq!(
            pick_area(&monitors, root, Some("1")).unwrap(),
            Rect::new(1920, 0, 2560, 1080)
        );
        assert_eq!(
            pick_area(&monitors, root, Some("DP-1")).unwrap(),
            Rect::new(0, 0, 1920, 1080)
        );
        assert_eq!(
            pick_area(&monitors, root, Some("primary")).unwrap(),
            Rect::new(1920, 0, 2560, 1080)
        );
        assert!(pick_area(&monitors, root, Some("7")).is_err());
        assert!(pick_area(&[], root, Some("0")).is_err());
    }
}
