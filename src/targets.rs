//! Launchers for machines that do not run NIRUREMOTE: Windows and GNOME/KDE
//! Wayland hosts over RDP (FreeRDP), macOS Screen Sharing over VNC
//! (TigerVNC), and a plain SSH shell in a terminal.
//!
//! Each launcher blocks until the client exits, or until SIGINT, SIGTERM or
//! SIGHUP arrives (then the client is stopped). Clients get PR_SET_PDEATHSIG
//! so they never outlive NIRUREMOTE.
//!
//! Passwords never appear in argv or the environment:
//! - FreeRDP gets `/from-stdin:force` and reads exactly one line, the
//!   password, from a pipe before it connects (checked with FreeRDP 3.15:
//!   with `/u:` and `/d:` on the command line it prompts only `Password: `;
//!   without `/u:` it still reads only the password).
//! - TigerVNC gets `-passwd FILE`: an 8-byte VNC-obfuscated password file
//!   (mode 0600, in the private runtime directory) that is deleted when the
//!   viewer ends. The obfuscation is the fixed-key DES that every VNC viewer
//!   uses for password files; it is not encryption, only a format, which is
//!   why the file lives in a 0700 tmpfs directory for as long as the viewer
//!   runs and no longer. VNC authentication uses at most 8 characters.
//!
//! All argument lists are built by pure functions so they can be tested
//! without starting anything.

use crate::events::{Event, watch_exit, watch_signals};
use crate::util::{configure_child, find_in_path, is_valid_host, run_capped, sanitize, stop_child};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spec {
    /// Display name, used for window titles.
    pub name: String,
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub domain: Option<String>,
    /// From the keyring; never put in argv.
    pub password: Option<String>,
    /// Extra options: `audio`, `fullscreen`, `monitor`, `admin`, `gateway`
    /// (RDP); `view_only`, `fullscreen` (VNC).
    pub options: BTreeMap<String, String>,
}

impl Spec {
    fn flag(&self, key: &str) -> bool {
        self.options.get(key).is_some_and(|value| value == "true")
    }

    fn option(&self, key: &str) -> Option<&str> {
        self.options
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    fn title(&self, protocol: &str) -> String {
        let name = sanitize(self.name.trim());
        let name = if name.is_empty() {
            self.host.clone()
        } else {
            name
        };
        format!("{name} ({protocol})")
    }

    fn check(&self) -> Result<(), String> {
        if !is_valid_host(&self.host) {
            return Err(format!("invalid host {:?}", sanitize(&self.host)));
        }
        if self.port == Some(0) {
            return Err("invalid port 0".into());
        }
        if let Some(user) = &self.user {
            if !crate::connections::is_valid_user(user) {
                return Err(format!("invalid user {:?}", sanitize(user)));
            }
        }
        if let Some(domain) = &self.domain {
            if domain.is_empty()
                || !domain.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
                })
            {
                return Err(format!("invalid domain {:?}", sanitize(domain)));
            }
        }
        if let Some(password) = &self.password {
            if password.contains(['\n', '\r', '\0']) {
                return Err("the stored password contains a line break or NUL".into());
            }
        }
        Ok(())
    }
}

fn is_ipv6(host: &str) -> bool {
    host.contains(':')
}

// ---------------------------------------------------------------------------
// RDP (FreeRDP)
// ---------------------------------------------------------------------------

const FREERDP: &[&str] = &[
    "xfreerdp3",
    "xfreerdp",
    "sdl-freerdp3",
    "sdl-freerdp",
    "wlfreerdp3",
    "wlfreerdp",
];

/// What a FreeRDP binary understands, read from its `--help` text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RdpCaps {
    pub from_stdin: bool,
    pub from_stdin_force: bool,
    pub wm_class: bool,
    pub title: bool,
    /// `+dynamic-resolution` (3.x help) or `/dynamic-resolution` (2.x).
    pub dynamic_resolution: Option<&'static str>,
    /// `/cert:tofu` (2.x late and 3.x) or `/cert-tofu` (old 2.x).
    pub cert_tofu: Option<&'static str>,
    pub clipboard: bool,
    pub sound: bool,
    pub gateway: bool,
}

pub fn parse_rdp_caps(help: &str) -> RdpCaps {
    let has = |needle: &str| help.contains(needle);
    RdpCaps {
        from_stdin: has("/from-stdin"),
        from_stdin_force: has("/from-stdin[: force]")
            || has("/from-stdin[:force]")
            || has("<force>"),
        wm_class: has("/wm-class"),
        title: has("/t:") || has("/title"),
        dynamic_resolution: if has("+dynamic-resolution") {
            Some("+dynamic-resolution")
        } else if has("dynamic-resolution") {
            Some("/dynamic-resolution")
        } else {
            None
        },
        cert_tofu: if has("/cert:") && has("tofu") {
            Some("/cert:tofu")
        } else if has("/cert-tofu") {
            Some("/cert-tofu")
        } else {
            None
        },
        clipboard: has("clipboard"),
        sound: has("/sound"),
        gateway: has("/gateway"),
    }
}

fn find_freerdp() -> Option<PathBuf> {
    FREERDP.iter().find_map(|name| find_in_path(name))
}

fn rdp_caps(binary: &Path) -> RdpCaps {
    let output = run_capped(
        &binary.display().to_string(),
        &["--help"],
        Duration::from_secs(5),
        512 * 1024,
    );
    match output {
        Ok(output) => parse_rdp_caps(&format!(
            "{}\n{}",
            output.stdout_text(),
            output.stderr_text()
        )),
        Err(_) => RdpCaps::default(),
    }
}

/// The FreeRDP argument list for `spec`. The password is never in it; when
/// `spec.password` is set and the binary can read stdin, `/from-stdin` is
/// added and the caller writes the password to the child's stdin.
pub fn rdp_args(spec: &Spec, caps: &RdpCaps) -> Result<Vec<String>, String> {
    spec.check()?;
    let mut args = Vec::new();
    let server = match (spec.port, is_ipv6(&spec.host)) {
        (Some(port), true) => format!("[{}]:{port}", spec.host),
        (Some(port), false) => format!("{}:{port}", spec.host),
        (None, _) => spec.host.clone(),
    };
    args.push(format!("/v:{server}"));
    if let Some(user) = &spec.user {
        args.push(format!("/u:{user}"));
    }
    if let Some(domain) = &spec.domain {
        args.push(format!("/d:{domain}"));
    }
    if spec.password.is_some() && caps.from_stdin {
        args.push(if caps.from_stdin_force {
            "/from-stdin:force".into()
        } else {
            "/from-stdin".into()
        });
    }
    if let Some(flag) = caps.dynamic_resolution {
        args.push(flag.into());
    }
    if caps.clipboard {
        args.push("+clipboard".into());
    }
    if let Some(flag) = caps.cert_tofu {
        args.push(flag.into());
    }
    if caps.wm_class {
        args.push("/wm-class:niruremote-viewer".into());
    }
    if caps.title {
        args.push(format!("/t:{}", spec.title("rdp")));
    }
    if spec.flag("audio") && caps.sound {
        args.push("/sound".into());
    }
    if spec.flag("admin") {
        args.push("/admin".into());
    }
    if let Some(monitor) = spec.option("monitor") {
        if !monitor
            .chars()
            .all(|character| character.is_ascii_digit() || character == ',')
        {
            return Err(format!("invalid monitor list {:?}", sanitize(monitor)));
        }
        args.push(format!("/monitors:{monitor}"));
        args.push("/f".into());
    } else if spec.flag("multimon") {
        args.push("/multimon".into());
        args.push("/f".into());
    } else if spec.flag("fullscreen") {
        args.push("/f".into());
    }
    if let Some(gateway) = spec.option("gateway") {
        if !is_valid_host(gateway) {
            return Err(format!("invalid gateway {:?}", sanitize(gateway)));
        }
        if !caps.gateway {
            return Err("this FreeRDP does not support /gateway".into());
        }
        // FreeRDP 3 syntax. No gateway credentials are given, so the
        // server credentials are used and no second password is read.
        args.push(format!("/gateway:g:{gateway},usage-method:direct"));
    }
    Ok(args)
}

pub fn rdp_install_hint() -> &'static str {
    "No FreeRDP client found. Install it: Debian/Ubuntu: sudo apt install freerdp3-x11 \
     (or freerdp2-x11); Arch: sudo pacman -S freerdp; Void: sudo xbps-install freerdp; \
     Fedora: sudo dnf install freerdp"
}

pub fn rdp(spec: &Spec) -> Result<(), String> {
    let binary = find_freerdp().ok_or_else(|| rdp_install_hint().to_string())?;
    let caps = rdp_caps(&binary);
    let args = rdp_args(spec, &caps)?;
    let mut command = Command::new(&binary);
    command.args(&args);
    let stdin_password = spec.password.as_deref().filter(|_| caps.from_stdin);
    if spec.password.is_some() && stdin_password.is_none() {
        eprintln!("niruremote: this FreeRDP cannot read a password from stdin; it will ask for it");
    }
    let name = binary_name(&binary);
    let status = run_client(&mut command, stdin_password, &name)?;
    match status {
        // 0-2 and 11-12 are normal ends: user or server disconnect, logoff.
        None | Some(0..=2) | Some(11..=12) => Ok(()),
        Some(code) => Err(format!("{name} ended with exit code {code}")),
    }
}

// ---------------------------------------------------------------------------
// VNC (TigerVNC, Remmina fallback)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VncClient {
    TigerVnc(PathBuf),
    Remmina(PathBuf),
}

fn find_vnc_client() -> Option<VncClient> {
    match crate::viewer::find_vnc()? {
        crate::viewer::VncViewer::TigerVnc(path) => Some(VncClient::TigerVnc(path)),
        crate::viewer::VncViewer::Remmina(path) => Some(VncClient::Remmina(path)),
    }
}

/// Program arguments for a VNC client. TigerVNC has no window title option
/// (the title is the remote desktop name), so the name is not used there.
pub fn vnc_args(
    client: &VncClient,
    spec: &Spec,
    password_file: Option<&Path>,
) -> Result<Vec<String>, String> {
    spec.check()?;
    let port = spec.port.unwrap_or(5900);
    let host = if is_ipv6(&spec.host) {
        format!("[{}]", spec.host)
    } else {
        spec.host.clone()
    };
    let mut args = Vec::new();
    match client {
        VncClient::TigerVnc(_) => {
            args.push("-Shared".to_string());
            if spec.flag("view_only") {
                args.push("-ViewOnly".into());
            }
            if spec.flag("fullscreen") {
                args.push("-FullScreen".into());
            }
            if let Some(file) = password_file {
                args.push("-passwd".into());
                args.push(file.display().to_string());
            }
            args.push(format!("{host}::{port}"));
        }
        VncClient::Remmina(_) => {
            args.push("-c".into());
            args.push(format!("vnc://{host}:{port}"));
        }
    }
    Ok(args)
}

pub fn vnc_install_hint() -> &'static str {
    "No VNC viewer found. Install TigerVNC: Debian/Ubuntu: sudo apt install tigervnc-viewer; \
     Arch: sudo pacman -S tigervnc; Void: sudo xbps-install tigervnc; \
     Fedora: sudo dnf install tigervnc"
}

pub fn vnc(spec: &Spec) -> Result<(), String> {
    let client = find_vnc_client().ok_or_else(|| vnc_install_hint().to_string())?;
    let (binary, password_file) = match &client {
        VncClient::TigerVnc(binary) => {
            let file = match spec.password.as_deref() {
                Some(password) => Some(PasswordFile::create(password)?),
                None => None,
            };
            (binary.clone(), file)
        }
        VncClient::Remmina(binary) => {
            if spec.password.is_some() {
                eprintln!(
                    "niruremote: Remmina cannot take the stored password; it will ask for it"
                );
            }
            (binary.clone(), None)
        }
    };
    let args = vnc_args(
        &client,
        spec,
        password_file.as_ref().map(|file| file.path.as_path()),
    )?;
    let mut command = Command::new(&binary);
    command.args(&args);
    let name = binary_name(&binary);
    let status = run_client(&mut command, None, &name);
    drop(password_file);
    match status? {
        None | Some(0) => Ok(()),
        Some(code) => Err(format!("{name} ended with exit code {code}")),
    }
}

/// A VNC password file that is removed when dropped.
struct PasswordFile {
    path: PathBuf,
}

impl PasswordFile {
    fn create(password: &str) -> Result<Self, String> {
        let directory = crate::util::runtime_dir();
        crate::util::ensure_private_dir(&directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?;
        let path = directory.join(format!(
            "vncpasswd-{}-{}",
            std::process::id(),
            crate::util::random_secret(10)?
        ));
        let mut file = crate::util::create_private_file(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let guard = Self { path };
        let mut obfuscated = vnc_obfuscate(password);
        let written = file.write_all(&obfuscated).and_then(|_| file.sync_all());
        obfuscated.fill(0);
        written.map_err(|error| format!("{}: {error}", guard.path.display()))?;
        Ok(guard)
    }
}

impl Drop for PasswordFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The VNC password file format (`vncpasswd -f`): the first 8 bytes of the
/// password, zero padded, DES-encrypted with the fixed key
/// 23 52 6b 06 23 4e 58 07 whose bytes are bit-reversed (a quirk of the
/// original d3des code). This is obfuscation, not protection.
pub fn vnc_obfuscate(password: &str) -> [u8; 8] {
    const KEY: [u8; 8] = [23, 82, 107, 6, 35, 78, 88, 7];
    let mut block = [0u8; 8];
    for (slot, byte) in block.iter_mut().zip(password.bytes()) {
        *slot = byte;
    }
    let key = KEY.map(u8::reverse_bits);
    let result = des_encrypt_block(&key, &block);
    block.fill(0);
    result
}

// A compact single-block DES (FIPS 46-3), only for the VNC password format.
const IP: [u8; 64] = [
    58, 50, 42, 34, 26, 18, 10, 2, 60, 52, 44, 36, 28, 20, 12, 4, 62, 54, 46, 38, 30, 22, 14, 6,
    64, 56, 48, 40, 32, 24, 16, 8, 57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11, 3, 61,
    53, 45, 37, 29, 21, 13, 5, 63, 55, 47, 39, 31, 23, 15, 7,
];
const FP: [u8; 64] = [
    40, 8, 48, 16, 56, 24, 64, 32, 39, 7, 47, 15, 55, 23, 63, 31, 38, 6, 46, 14, 54, 22, 62, 30,
    37, 5, 45, 13, 53, 21, 61, 29, 36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19, 59, 27,
    34, 2, 42, 10, 50, 18, 58, 26, 33, 1, 41, 9, 49, 17, 57, 25,
];
const E: [u8; 48] = [
    32, 1, 2, 3, 4, 5, 4, 5, 6, 7, 8, 9, 8, 9, 10, 11, 12, 13, 12, 13, 14, 15, 16, 17, 16, 17, 18,
    19, 20, 21, 20, 21, 22, 23, 24, 25, 24, 25, 26, 27, 28, 29, 28, 29, 30, 31, 32, 1,
];
const P: [u8; 32] = [
    16, 7, 20, 21, 29, 12, 28, 17, 1, 15, 23, 26, 5, 18, 31, 10, 2, 8, 24, 14, 32, 27, 3, 9, 19,
    13, 30, 6, 22, 11, 4, 25,
];
const PC1: [u8; 56] = [
    57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18, 10, 2, 59, 51, 43, 35, 27, 19, 11, 3, 60,
    52, 44, 36, 63, 55, 47, 39, 31, 23, 15, 7, 62, 54, 46, 38, 30, 22, 14, 6, 61, 53, 45, 37, 29,
    21, 13, 5, 28, 20, 12, 4,
];
const PC2: [u8; 48] = [
    14, 17, 11, 24, 1, 5, 3, 28, 15, 6, 21, 10, 23, 19, 12, 4, 26, 8, 16, 7, 27, 20, 13, 2, 41, 52,
    31, 37, 47, 55, 30, 40, 51, 45, 33, 48, 44, 49, 39, 56, 34, 53, 46, 42, 50, 36, 29, 32,
];
const SHIFTS: [u8; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];
const SBOX: [[u8; 64]; 8] = [
    [
        14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7, 0, 15, 7, 4, 14, 2, 13, 1, 10, 6, 12,
        11, 9, 5, 3, 8, 4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0, 15, 12, 8, 2, 4, 9,
        1, 7, 5, 11, 3, 14, 10, 0, 6, 13,
    ],
    [
        15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10, 3, 13, 4, 7, 15, 2, 8, 14, 12, 0, 1,
        10, 6, 9, 11, 5, 0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15, 13, 8, 10, 1, 3, 15,
        4, 2, 11, 6, 7, 12, 0, 5, 14, 9,
    ],
    [
        10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8, 13, 7, 0, 9, 3, 4, 6, 10, 2, 8, 5,
        14, 12, 11, 15, 1, 13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7, 1, 10, 13, 0, 6,
        9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12,
    ],
    [
        7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15, 13, 8, 11, 5, 6, 15, 0, 3, 4, 7, 2,
        12, 1, 10, 14, 9, 10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4, 3, 15, 0, 6, 10, 1,
        13, 8, 9, 4, 5, 11, 12, 7, 2, 14,
    ],
    [
        2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9, 14, 11, 2, 12, 4, 7, 13, 1, 5, 0, 15,
        10, 3, 9, 8, 6, 4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14, 11, 8, 12, 7, 1, 14,
        2, 13, 6, 15, 0, 9, 10, 4, 5, 3,
    ],
    [
        12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11, 10, 15, 4, 2, 7, 12, 9, 5, 6, 1, 13,
        14, 0, 11, 3, 8, 9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6, 4, 3, 2, 12, 9, 5,
        15, 10, 11, 14, 1, 7, 6, 0, 8, 13,
    ],
    [
        4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1, 13, 0, 11, 7, 4, 9, 1, 10, 14, 3, 5,
        12, 2, 15, 8, 6, 1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2, 6, 11, 13, 8, 1, 4,
        10, 7, 9, 5, 0, 15, 14, 2, 3, 12,
    ],
    [
        13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7, 1, 15, 13, 8, 10, 3, 7, 4, 12, 5, 6,
        11, 0, 14, 9, 2, 7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8, 2, 1, 14, 7, 4, 10,
        8, 13, 15, 12, 9, 0, 3, 5, 6, 11,
    ],
];

/// Apply a 1-based bit permutation table to the top `width` bits of `input`.
fn permute(input: u64, width: u32, table: &[u8]) -> u64 {
    table.iter().fold(0u64, |out, &position| {
        (out << 1) | ((input >> (width - u32::from(position))) & 1)
    })
}

fn des_encrypt_block(key: &[u8; 8], block: &[u8; 8]) -> [u8; 8] {
    let key = u64::from_be_bytes(*key);
    let permuted = permute(key, 64, &PC1);
    let (mut c, mut d) = ((permuted >> 28) & 0x0fff_ffff, permuted & 0x0fff_ffff);
    let mut subkeys = [0u64; 16];
    for (round, shift) in SHIFTS.iter().enumerate() {
        let shift = u32::from(*shift);
        c = ((c << shift) | (c >> (28 - shift))) & 0x0fff_ffff;
        d = ((d << shift) | (d >> (28 - shift))) & 0x0fff_ffff;
        subkeys[round] = permute((c << 28) | d, 56, &PC2);
    }
    let data = permute(u64::from_be_bytes(*block), 64, &IP);
    let (mut left, mut right) = (data >> 32, data & 0xffff_ffff);
    for subkey in subkeys {
        let expanded = permute(right, 32, &E) ^ subkey;
        let mut substituted = 0u64;
        for (index, sbox) in SBOX.iter().enumerate() {
            let six = (expanded >> (42 - 6 * index)) & 0x3f;
            let row = ((six & 0x20) >> 4) | (six & 1);
            let column = (six >> 1) & 0x0f;
            substituted = (substituted << 4) | u64::from(sbox[(row * 16 + column) as usize]);
        }
        let next = left ^ permute(substituted, 32, &P);
        left = right;
        right = next;
    }
    permute((right << 32) | left, 64, &FP).to_be_bytes()
}

// ---------------------------------------------------------------------------
// SSH in a terminal
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminal {
    Niruterm,
    Kitty,
    Xterm,
}

impl Terminal {
    fn program(self) -> &'static str {
        match self {
            Terminal::Niruterm => "niruterm",
            Terminal::Kitty => "kitty",
            Terminal::Xterm => "xterm",
        }
    }
}

fn find_terminal() -> Option<(Terminal, PathBuf)> {
    [Terminal::Niruterm, Terminal::Kitty, Terminal::Xterm]
        .into_iter()
        .find_map(|terminal| find_in_path(terminal.program()).map(|path| (terminal, path)))
}

/// `ssh [-p PORT] -- [user@]host` as argv elements.
pub fn ssh_command(spec: &Spec) -> Result<Vec<String>, String> {
    spec.check()?;
    let mut args = vec!["ssh".to_string()];
    if let Some(port) = spec.port {
        args.push("-p".into());
        args.push(port.to_string());
    }
    args.push("--".into());
    args.push(match &spec.user {
        Some(user) => format!("{user}@{}", spec.host),
        None => spec.host.clone(),
    });
    Ok(args)
}

/// Terminal arguments that run `ssh_command(spec)` in a new window.
pub fn terminal_args(terminal: Terminal, spec: &Spec) -> Result<Vec<String>, String> {
    let ssh = ssh_command(spec)?;
    let title = spec.title("ssh");
    let mut args = match terminal {
        Terminal::Niruterm => vec![
            "--title".to_string(),
            title,
            "--class".into(),
            "niruremote-ssh".into(),
            "-e".into(),
        ],
        Terminal::Kitty => vec![
            "--title".to_string(),
            title,
            "--class".into(),
            "niruremote-ssh".into(),
        ],
        Terminal::Xterm => vec![
            "-T".to_string(),
            title,
            "-class".into(),
            "niruremote-ssh".into(),
            "-e".into(),
        ],
    };
    args.extend(ssh);
    Ok(args)
}

pub fn ssh_install_hint() -> &'static str {
    "No terminal found for SSH. Install NIRUTERM, kitty or xterm \
     (Debian/Ubuntu: sudo apt install kitty)"
}

pub fn ssh(spec: &Spec) -> Result<(), String> {
    let (terminal, binary) = find_terminal().ok_or_else(|| ssh_install_hint().to_string())?;
    if find_in_path("ssh").is_none() {
        return Err("ssh is not installed (Debian/Ubuntu: sudo apt install openssh-client)".into());
    }
    let args = terminal_args(terminal, spec)?;
    let mut command = Command::new(&binary);
    command.args(&args);
    run_client(&mut command, None, terminal.program())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Plans and the shared runner
// ---------------------------------------------------------------------------

fn quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg.chars().all(|character| {
            character.is_ascii_alphanumeric() || "/:.,_+-=@[]%".contains(character)
        });
    if plain {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn join(program: &str, args: &[String]) -> String {
    std::iter::once(quote(program))
        .chain(args.iter().map(|arg| quote(arg)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A one-line description of what `rdp`, `vnc` or `ssh` would run (for
/// `connect --print`). A password is shown only as `(from keyring)`.
pub fn plan(protocol: &str, spec: &Spec) -> String {
    let result = match protocol {
        "rdp" => match find_freerdp() {
            None => Err(rdp_install_hint().to_string()),
            Some(binary) => {
                let caps = rdp_caps(&binary);
                rdp_args(spec, &caps).map(|args| {
                    let mut line = join(&binary.display().to_string(), &args);
                    if spec.password.is_some() {
                        if caps.from_stdin {
                            line.push_str(" < password (from keyring)");
                        } else {
                            line.push_str(" (password from keyring not supported by this FreeRDP)");
                        }
                    }
                    line
                })
            }
        },
        "vnc" => match find_vnc_client() {
            None => Err(vnc_install_hint().to_string()),
            Some(client) => {
                let placeholder = PathBuf::from("(from keyring)");
                let file = match (&client, spec.password.is_some()) {
                    (VncClient::TigerVnc(_), true) => Some(placeholder.as_path()),
                    _ => None,
                };
                let binary = match &client {
                    VncClient::TigerVnc(path) | VncClient::Remmina(path) => path.clone(),
                };
                vnc_args(&client, spec, file).map(|args| join(&binary.display().to_string(), &args))
            }
        },
        "ssh" => match find_terminal() {
            None => Err(ssh_install_hint().to_string()),
            Some((terminal, binary)) => {
                terminal_args(terminal, spec).map(|args| join(&binary.display().to_string(), &args))
            }
        },
        other => Err(format!("no launcher for protocol {:?}", sanitize(other))),
    };
    result.unwrap_or_else(|error| format!("cannot connect: {error}"))
}

fn binary_name(binary: &Path) -> String {
    binary
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("client")
        .to_string()
}

/// Start a client, optionally feed one line to its stdin, and block until
/// it exits or a signal arrives (then stop it). Returns the exit code, or
/// `None` when it was stopped by us or killed by a signal.
fn run_client(
    command: &mut Command,
    stdin_line: Option<&str>,
    name: &str,
) -> Result<Option<i32>, String> {
    command
        .stdin(if stdin_line.is_some() {
            Stdio::piped()
        } else {
            Stdio::inherit()
        })
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    configure_child(command, false, true);
    let (sender, receiver) = mpsc::channel();
    watch_signals(sender.clone())?;
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            restore_signals();
            return Err(format!("could not start {name}: {error}"));
        }
    };
    if let Some(line) = stdin_line {
        if let Some(mut stdin) = child.stdin.take() {
            let mut buffer = Vec::with_capacity(line.len() + 1);
            buffer.extend_from_slice(line.as_bytes());
            buffer.push(b'\n');
            // A client that exits early closes the pipe; that is not an error
            // here, its exit status tells what happened.
            let _ = stdin.write_all(&buffer);
            buffer.fill(0);
        }
    }
    watch_exit(child.id(), "client", sender);
    let mut stopped = false;
    for event in receiver.iter() {
        match event {
            Event::Exited(_) => break,
            Event::Signal => {
                stopped = true;
                stop_child(&mut child, Duration::from_secs(3));
                break;
            }
            _ => {}
        }
    }
    restore_signals();
    let status = child.wait().map_err(|error| format!("{name}: {error}"))?;
    Ok(if stopped { None } else { status.code() })
}

fn restore_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELP_3: &str = "Usage: xfreerdp3 [file] [options] [/v:<server>[:port]]
    /cert: [deny,ignore,name:<name>,tofu,fingerprint:<hash>:<hash as hex>[,
    [-|/]clipboard[: [[use-selection:<atom>],[direction-to:[
    /d: <domain>                      Domain
    +dynamic-resolution               Enable Send resolution updates when the
    /from-stdin[: force]              Read credentials from stdin. With <force>
    /gateway: g:<gateway>[:<port>],u:<user>,d:<domain>,p:<password>,
    /p: <password>                    Password
    /sound[: [sys:<sys>,][dev:<dev>,][format:<format>,][rate:<rate>,]
    /t: <title>                       Window title
    /u: [[<domain>\\]<user>|<user>[@<domain>]]
    /v: <server>[:port]               Server hostname
    /wm-class: <class-name>           Set the WM_CLASS hint for the window";

    const HELP_OLD: &str = "Usage: xfreerdp [file] [options] [/v:<server>[:port]]
    /cert-tofu                        Automatically accept certificate on first connect
    /dynamic-resolution               Send resolution updates when the window is resized
    /t:<title>                        Window title
    +clipboard                        Redirect clipboard";

    fn spec() -> Spec {
        Spec {
            name: "Work PC".into(),
            host: "workpc.tail1234.ts.net".into(),
            port: None,
            user: Some("nicklas".into()),
            domain: Some("CORP".into()),
            password: Some("Hunter2-secret".into()),
            options: BTreeMap::new(),
        }
    }

    fn assert_no_password(args: &[String]) {
        for arg in args {
            assert!(!arg.contains("Hunter2"), "password leaked into {arg}");
            assert!(!arg.starts_with("/p:"), "password flag in {arg}");
        }
    }

    #[test]
    fn freerdp_caps_are_detected() {
        let caps = parse_rdp_caps(HELP_3);
        assert!(caps.from_stdin && caps.from_stdin_force && caps.wm_class && caps.title);
        assert_eq!(caps.dynamic_resolution, Some("+dynamic-resolution"));
        assert_eq!(caps.cert_tofu, Some("/cert:tofu"));
        assert!(caps.sound && caps.gateway && caps.clipboard);
        let old = parse_rdp_caps(HELP_OLD);
        assert!(!old.from_stdin && !old.wm_class);
        assert_eq!(old.dynamic_resolution, Some("/dynamic-resolution"));
        assert_eq!(old.cert_tofu, Some("/cert-tofu"));
        assert_eq!(parse_rdp_caps(""), RdpCaps::default());
    }

    #[test]
    fn rdp_arguments() {
        let caps = parse_rdp_caps(HELP_3);
        let args = rdp_args(&spec(), &caps).unwrap();
        assert_eq!(
            args,
            [
                "/v:workpc.tail1234.ts.net",
                "/u:nicklas",
                "/d:CORP",
                "/from-stdin:force",
                "+dynamic-resolution",
                "+clipboard",
                "/cert:tofu",
                "/wm-class:niruremote-viewer",
                "/t:Work PC (rdp)",
            ]
        );
        assert_no_password(&args);

        let mut other = spec();
        other.host = "fd7a:115c:a1e0::1".into();
        other.port = Some(3390);
        other.password = None;
        other.domain = None;
        other.options.insert("audio".into(), "true".into());
        other.options.insert("monitor".into(), "0,1".into());
        let args = rdp_args(&other, &caps).unwrap();
        assert_eq!(args[0], "/v:[fd7a:115c:a1e0::1]:3390");
        assert!(!args.iter().any(|arg| arg.contains("from-stdin")));
        assert!(args.contains(&"/sound".to_string()));
        assert!(args.contains(&"/monitors:0,1".to_string()));
        assert!(args.contains(&"/f".to_string()));

        // Old FreeRDP without /from-stdin: still no password in argv.
        let args = rdp_args(&spec(), &parse_rdp_caps(HELP_OLD)).unwrap();
        assert_no_password(&args);
        assert!(args.contains(&"/cert-tofu".to_string()));

        let mut gateway = spec();
        gateway
            .options
            .insert("gateway".into(), "gw.example.com".into());
        let args = rdp_args(&gateway, &caps).unwrap();
        assert!(args.contains(&"/gateway:g:gw.example.com,usage-method:direct".to_string()));
        assert_no_password(&args);
    }

    #[test]
    fn hostile_specs_are_refused() {
        let caps = parse_rdp_caps(HELP_3);
        for host in ["-oProxyCommand=x", "a;b", "$(id)", "", "a b"] {
            let mut bad = spec();
            bad.host = host.into();
            assert!(rdp_args(&bad, &caps).is_err(), "{host}");
            assert!(ssh_command(&bad).is_err(), "{host}");
            assert!(
                vnc_args(&VncClient::TigerVnc("vncviewer".into()), &bad, None).is_err(),
                "{host}"
            );
        }
        let mut bad = spec();
        bad.user = Some("-oProxyCommand=x".into());
        assert!(ssh_command(&bad).is_err());
        let mut bad = spec();
        bad.domain = Some("a/b".into());
        assert!(rdp_args(&bad, &caps).is_err());
        let mut bad = spec();
        bad.password = Some("two\nlines".into());
        assert!(rdp_args(&bad, &caps).is_err());
        let mut bad = spec();
        bad.options.insert("gateway".into(), "$(id)".into());
        assert!(rdp_args(&bad, &caps).is_err());
        let mut bad = spec();
        bad.options.insert("monitor".into(), "0;1".into());
        assert!(rdp_args(&bad, &caps).is_err());
    }

    #[test]
    fn vnc_arguments() {
        let tiger = VncClient::TigerVnc("vncviewer".into());
        let mut mac = spec();
        mac.user = None;
        mac.domain = None;
        mac.host = "mac.ts.net".into();
        let file = PathBuf::from("/run/user/1000/niruremote/vncpasswd-1-x");
        let args = vnc_args(&tiger, &mac, Some(&file)).unwrap();
        assert_eq!(
            args,
            [
                "-Shared",
                "-passwd",
                "/run/user/1000/niruremote/vncpasswd-1-x",
                "mac.ts.net::5900"
            ]
        );
        assert_no_password(&args);
        mac.port = Some(5901);
        mac.options.insert("view_only".into(), "true".into());
        mac.host = "fd7a::5".into();
        let args = vnc_args(&tiger, &mac, None).unwrap();
        assert_eq!(args, ["-Shared", "-ViewOnly", "[fd7a::5]::5901"]);
        let remmina = VncClient::Remmina("remmina".into());
        let args = vnc_args(&remmina, &mac, None).unwrap();
        assert_eq!(args, ["-c", "vnc://[fd7a::5]:5901"]);
    }

    #[test]
    fn ssh_arguments() {
        let mut shell = spec();
        shell.port = Some(2222);
        assert_eq!(
            ssh_command(&shell).unwrap(),
            ["ssh", "-p", "2222", "--", "nicklas@workpc.tail1234.ts.net"]
        );
        let args = terminal_args(Terminal::Niruterm, &shell).unwrap();
        assert_eq!(
            args[..5],
            [
                "--title",
                "Work PC (ssh)",
                "--class",
                "niruremote-ssh",
                "-e"
            ]
        );
        assert_eq!(args[5], "ssh");
        let kitty = terminal_args(Terminal::Kitty, &shell).unwrap();
        assert_eq!(kitty[4], "ssh");
        let xterm = terminal_args(Terminal::Xterm, &shell).unwrap();
        assert_eq!(xterm[..2], ["-T", "Work PC (ssh)"]);
        for args in [args, kitty, xterm] {
            assert_no_password(&args);
            let dashes = args.iter().position(|arg| arg == "--").unwrap();
            assert_eq!(args[dashes + 1], "nicklas@workpc.tail1234.ts.net");
        }
        shell.user = None;
        shell.port = None;
        assert_eq!(
            ssh_command(&shell).unwrap(),
            ["ssh", "--", "workpc.tail1234.ts.net"]
        );
    }

    #[test]
    fn titles_strip_control_characters() {
        let mut odd = spec();
        odd.name = "Evil\u{1b}]0;x\u{7}".into();
        let args = terminal_args(Terminal::Kitty, &odd).unwrap();
        assert!(!args[1].chars().any(char::is_control));
        odd.name = String::new();
        assert_eq!(odd.title("vnc"), "workpc.tail1234.ts.net (vnc)");
    }

    #[test]
    fn des_matches_the_fips_vector() {
        let key = 0x1334_5779_9BBC_DFF1u64.to_be_bytes();
        let block = 0x0123_4567_89AB_CDEFu64.to_be_bytes();
        assert_eq!(
            u64::from_be_bytes(des_encrypt_block(&key, &block)),
            0x85E8_1354_0F0A_B405
        );
    }

    #[test]
    fn vnc_password_obfuscation_matches_vncpasswd() {
        // `printf password | vncpasswd -f | xxd -p`
        assert_eq!(
            vnc_obfuscate("password"),
            [0xdb, 0xd8, 0x3c, 0xfd, 0x72, 0x7a, 0x14, 0x58]
        );
        // Only the first 8 characters count.
        assert_eq!(vnc_obfuscate("password"), vnc_obfuscate("password-long"));
    }

    #[test]
    fn plans_hide_the_password() {
        for protocol in ["rdp", "vnc", "ssh", "telnet"] {
            let line = plan(protocol, &spec());
            assert!(!line.contains("Hunter2"), "{line}");
        }
        assert_eq!(quote("Work PC (rdp)"), "'Work PC (rdp)'");
        assert_eq!(quote("/v:host:3389"), "/v:host:3389");
        assert_eq!(quote("it's"), "'it'\\''s'");
    }
}
