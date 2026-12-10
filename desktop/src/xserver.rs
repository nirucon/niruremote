//! The desktop's X server.
//!
//! Preferred: the real Xorg binary with the `dummy` video driver, run as the
//! user (not through the setuid wrapper). It has RANDR 1.2 with arbitrary
//! modes, so the desktop follows the viewer's window size, plus DAMAGE,
//! MIT-SHM, XFIXES and XTEST for capture and input. It opens no device: input
//! comes only through XTEST from the NIRUREMOTE viewer.
//!
//! Fallback: Xvfb. Same extensions, but its RANDR cannot change the screen
//! size (xorg-server 21.1), so the size is fixed at start.

use crate::config::Server;
use crate::util;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    XorgDummy,
    Xvfb,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::XorgDummy => "xorg-dummy",
            Backend::Xvfb => "xvfb",
        }
    }
    pub fn resizable(self) -> bool {
        self == Backend::XorgDummy
    }
}

const XORG_BINARIES: &[&str] = &[
    "/usr/lib/xorg/Xorg",
    "/usr/libexec/Xorg",
    "/usr/lib/Xorg",
    "/usr/lib64/xorg/Xorg",
];
const DUMMY_DRIVERS: &[&str] = &[
    "/usr/lib/xorg/modules/drivers/dummy_drv.so",
    "/usr/lib64/xorg/modules/drivers/dummy_drv.so",
    "/usr/lib/x86_64-linux-gnu/xorg/modules/drivers/dummy_drv.so",
    "/usr/lib/aarch64-linux-gnu/xorg/modules/drivers/dummy_drv.so",
];

/// The real (not setuid) Xorg binary, when the dummy driver is installed.
pub fn xorg_dummy() -> Option<PathBuf> {
    if !DUMMY_DRIVERS.iter().any(|path| Path::new(path).exists()) {
        return None;
    }
    XORG_BINARIES.iter().map(PathBuf::from).find(|path| {
        fs::metadata(path)
            .map(|meta| meta.is_file() && meta.mode() & 0o4000 == 0 && meta.mode() & 0o111 != 0)
            .unwrap_or(false)
    })
}

pub fn xvfb() -> Option<PathBuf> {
    util::find_program("Xvfb")
}

pub fn choose(server: Server) -> Result<(Backend, PathBuf), String> {
    let dummy = xorg_dummy().map(|path| (Backend::XorgDummy, path));
    let vfb = xvfb().map(|path| (Backend::Xvfb, path));
    let found = match server {
        Server::Auto => dummy.or(vfb),
        Server::Xorg => dummy,
        Server::Xvfb => vfb,
    };
    found.ok_or_else(|| {
        format!(
            "no X server for a private desktop: install the Xorg dummy driver ({})",
            install_hint()
        )
    })
}

pub fn install_hint() -> &'static str {
    let id = fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                line.strip_prefix("ID=")
                    .map(|value| value.trim_matches('"').to_string())
            })
        })
        .unwrap_or_default();
    match id.as_str() {
        "debian" | "ubuntu" | "linuxmint" | "pop" => {
            "sudo apt-get install xserver-xorg-video-dummy"
        }
        "arch" | "endeavouros" | "manjaro" | "cachyos" => "sudo pacman -S xf86-video-dummy",
        "void" => "sudo xbps-install xf86-video-dummy",
        "fedora" => "sudo dnf install xorg-x11-drv-dummy",
        _ => "the xf86-video-dummy / xserver-xorg-video-dummy package",
    }
}

/// The Xorg configuration: one dummy screen whose virtual size holds up to
/// 7680x4320, no input devices, no GPU probing, no VT switching.
pub fn xorg_conf() -> String {
    format!(
        r#"# Written by niruremote-desktop; private to this desktop.
Section "ServerFlags"
    Option "AutoAddDevices" "false"
    Option "AutoEnableDevices" "false"
    Option "AutoAddGPU" "false"
    Option "AutoBindGPU" "false"
    Option "DontVTSwitch" "true"
    Option "DontZap" "true"
    Option "AllowMouseOpenFail" "true"
    Option "PciForceNone" "true"
EndSection

Section "Device"
    Identifier "niruremote-dummy"
    Driver "dummy"
    VideoRam {video_ram}
EndSection

Section "Monitor"
    Identifier "niruremote-monitor"
    HorizSync 5.0-1000.0
    VertRefresh 5.0-200.0
EndSection

Section "Screen"
    Identifier "niruremote-screen"
    Device "niruremote-dummy"
    Monitor "niruremote-monitor"
    DefaultDepth 24
    SubSection "Display"
        Depth 24
        Virtual {w} {h}
    EndSubSection
EndSection
"#,
        video_ram = (util::MAX_W as u64 * util::MAX_H as u64 * 4).div_ceil(1024) + 1024,
        w = util::MAX_W,
        h = util::MAX_H
    )
}

/// Write an Xauthority file with one MIT-MAGIC-COOKIE-1 entry for the
/// display (local family for this host, plus a wildcard entry). The cookie
/// never appears in argv.
pub fn write_xauthority(path: &Path, display: u32) -> Result<(), String> {
    let cookie = util::random_bytes(16)?;
    let host = fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|text| text.trim().to_string())
        .unwrap_or_default();
    let number = display.to_string();
    let mut data = Vec::new();
    let field = |data: &mut Vec<u8>, bytes: &[u8]| {
        data.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        data.extend_from_slice(bytes);
    };
    for (family, address) in [(256u16, host.as_bytes()), (65535u16, &b""[..])] {
        data.extend_from_slice(&family.to_be_bytes());
        field(&mut data, address);
        field(&mut data, number.as_bytes());
        field(&mut data, b"MIT-MAGIC-COOKIE-1");
        field(&mut data, &cookie);
    }
    util::write_private(path, &data, 0o600)
}

/// Is display `number` free (no lock file and no socket)?
pub fn display_free(number: u32) -> bool {
    !Path::new(&format!("/tmp/.X{number}-lock")).exists()
        && !Path::new(&format!("/tmp/.X11-unix/X{number}")).exists()
}

/// Remove the lock file and socket of a display whose server is gone, if
/// they belong to this user.
pub fn remove_stale_display_files(number: u32) {
    let lock = PathBuf::from(format!("/tmp/.X{number}-lock"));
    let server_alive = fs::read_to_string(&lock)
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .is_some_and(util::alive);
    if server_alive {
        return;
    }
    for path in [lock, PathBuf::from(format!("/tmp/.X11-unix/X{number}"))] {
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.uid() == util::uid()) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Arguments for the server. `displayfd` is the descriptor the server writes
/// its display number to when it accepts connections.
pub fn server_args(
    backend: Backend,
    number: u32,
    dir: &Path,
    size: (u32, u32),
    displayfd: i32,
) -> Vec<String> {
    let mut args = vec![
        format!(":{number}"),
        "-auth".into(),
        dir.join("Xauthority").display().to_string(),
        "-displayfd".into(),
        displayfd.to_string(),
        "-nolisten".into(),
        "tcp".into(),
        "-nolisten".into(),
        "local".into(),
        "-noreset".into(),
    ];
    match backend {
        Backend::XorgDummy => args.extend([
            "-config".into(),
            dir.join("xorg.conf").display().to_string(),
            "-configdir".into(),
            dir.join("xorg.conf.d").display().to_string(),
            "-logfile".into(),
            dir.join("xorg.log").display().to_string(),
            "-novtswitch".into(),
            "-sharevts".into(),
            "-keeptty".into(),
        ]),
        Backend::Xvfb => args.extend([
            "-screen".into(),
            "0".into(),
            format!("{}x{}x24", size.0, size.1),
        ]),
    }
    args
}

fn xrandr(display: &str, xauthority: &str, args: &[&str]) -> (bool, String) {
    let Some(binary) = util::find_program("xrandr") else {
        return (false, "xrandr is not installed".into());
    };
    let mut command = Command::new(binary);
    command
        .args(args)
        .env("DISPLAY", display)
        .env("XAUTHORITY", xauthority);
    crate::proc::run_bounded(&mut command, Duration::from_secs(5))
}

/// Give the Xorg dummy server evdev keycodes.
///
/// Without input devices Xorg's core keyboard uses the `base` rules, whose
/// xfree86 keycodes differ from the evdev ones of every real session for
/// AltGr, the arrows, Home/End, Super, Menu and more. The viewer sends evdev
/// keycodes, so they must mean the same keys here (AltGr dead keys, Compose,
/// the password gate). Later `setxkbmap -layout` calls of the session keep
/// the rules. Returns why it failed.
pub fn evdev_keycodes(display: &str, xauthority: &str) -> Result<(), String> {
    let Some(binary) = util::find_program("setxkbmap") else {
        return Err("setxkbmap is not installed".into());
    };
    let mut command = Command::new(binary);
    command
        .args(["-rules", "evdev", "-model", "pc105", "-layout", "us"])
        .env("DISPLAY", display)
        .env("XAUTHORITY", xauthority);
    let (ok, out) = crate::proc::run_bounded(&mut command, Duration::from_secs(5));
    if ok {
        Ok(())
    } else {
        Err(util::clean_text(&out))
    }
}

/// Set the screen to `w`x`h` with RANDR (Xorg dummy only). Modes made
/// earlier by this program and no longer used are removed.
pub fn resize(display: &str, xauthority: &str, (w, h): (u32, u32)) -> Result<(), String> {
    let (ok, query) = xrandr(display, xauthority, &["--query"]);
    if !ok {
        return Err(format!("xrandr failed: {}", util::clean_text(&query)));
    }
    let output = query
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let name = parts.next()?;
            (parts.next() == Some("connected")).then(|| name.to_string())
        })
        .ok_or_else(|| "no connected RANDR output on the desktop".to_string())?;
    let name = format!("nrd{w}x{h}");
    let old: Vec<String> = query
        .split_whitespace()
        .filter(|word| word.starts_with("nrd") && *word != name)
        .map(str::to_string)
        .collect();
    if !query.contains(&name) {
        // Plausible timings for a 60 Hz mode; the dummy driver accepts any
        // mode within the monitor ranges in xorg.conf.
        let htotal = w + 160;
        let vtotal = h + 30;
        let clock = format!("{:.2}", htotal as f64 * vtotal as f64 * 60.0 / 1_000_000.0);
        let (hs, he, vs, ve) = (w + 48, w + 80, h + 3, h + 8);
        let numbers = [
            w.to_string(),
            hs.to_string(),
            he.to_string(),
            htotal.to_string(),
            h.to_string(),
            vs.to_string(),
            ve.to_string(),
            vtotal.to_string(),
        ];
        let mut args: Vec<&str> = vec!["--newmode", &name, &clock];
        args.extend(numbers.iter().map(String::as_str));
        let (ok, text) = xrandr(display, xauthority, &args);
        if !ok {
            return Err(format!(
                "xrandr --newmode failed: {}",
                util::clean_text(&text)
            ));
        }
        let (ok, text) = xrandr(display, xauthority, &["--addmode", &output, &name]);
        if !ok {
            return Err(format!(
                "xrandr --addmode failed: {}",
                util::clean_text(&text)
            ));
        }
    }
    let (ok, text) = xrandr(display, xauthority, &["--output", &output, "--mode", &name]);
    if !ok {
        return Err(format!("xrandr --mode failed: {}", util::clean_text(&text)));
    }
    for mode in old {
        let mode = mode.trim_end_matches(['*', '+']).to_string();
        let _ = xrandr(display, xauthority, &["--delmode", &output, &mode]);
        let _ = xrandr(display, xauthority, &["--rmmode", &mode]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conf_holds_largest_screen() {
        let conf = xorg_conf();
        assert!(conf.contains("Virtual 7680 4320"));
        assert!(conf.contains("Driver \"dummy\""));
        let ram: u64 = conf
            .lines()
            .find_map(|line| line.trim().strip_prefix("VideoRam "))
            .unwrap()
            .parse()
            .unwrap();
        assert!(ram * 1024 >= 7680 * 4320 * 4);
    }

    #[test]
    fn xauthority_format() {
        let dir = std::env::temp_dir().join(format!("nrd-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Xauthority");
        write_xauthority(&path, 642).unwrap();
        let data = fs::read(&path).unwrap();
        assert_eq!(&data[0..2], &256u16.to_be_bytes());
        assert!(data.windows(18).any(|w| w == b"MIT-MAGIC-COOKIE-1"));
        assert!(data.windows(3).any(|w| w == b"642"));
        let mode = fs::metadata(&path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn args_never_listen_on_tcp() {
        let args = server_args(Backend::XorgDummy, 640, Path::new("/x"), (800, 600), 3);
        let joined = args.join(" ");
        assert!(joined.contains("-nolisten tcp"));
        assert!(joined.contains("-displayfd 3"));
        assert!(!joined.contains("-listen"));
    }
}
