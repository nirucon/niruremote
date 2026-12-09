//! Private audio for a desktop: its own PipeWire, WirePlumber and PulseAudio
//! server in the desktop's runtime directory, with no device monitors and
//! one null sink as the only output. Applications in the desktop play into
//! the sink; NIRUREMOTE captures its monitor and sends it to the client. The
//! host's sound cards, default devices and volumes are never touched.

use crate::state::Audio;
use std::fs;
use std::path::Path;

pub const SINK: &str = "niruremote-desktop";

const PIPEWIRE_FRAGMENT: &str = r#"# Written by niruremote-desktop: the desktop's only output.
context.objects = [
    {   factory = adapter
        args = {
            factory.name     = support.null-audio-sink
            node.name        = "niruremote-desktop"
            node.description = "NIRUREMOTE desktop"
            media.class      = "Audio/Sink"
            audio.position   = [ FL FR ]
            audio.rate       = 48000
            priority.session = 2000
            priority.driver  = 2000
            monitor.channel-volumes = true
        }
    }
]
"#;

const WIREPLUMBER_FRAGMENT: &str = r#"# Written by niruremote-desktop: no hardware in a private desktop.
wireplumber.profiles = {
    main = {
        monitor.alsa = disabled
        monitor.alsa-midi = disabled
        monitor.bluez = disabled
        monitor.bluez-midi = disabled
        monitor.v4l2 = disabled
        monitor.libcamera = disabled
    }
}
"#;

/// Write the configuration under `dir/audio/` (used as XDG_CONFIG_HOME and
/// XDG_STATE_HOME of the audio servers only, so the user's own PipeWire
/// settings and saved default devices are neither used nor changed).
pub fn prepare(dir: &Path) -> Result<(), String> {
    let config = dir.join("audio/config");
    let write = |path: &Path, text: &str| -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
    };
    write(
        &config.join("pipewire/pipewire.conf.d/50-niruremote-desktop.conf"),
        PIPEWIRE_FRAGMENT,
    )?;
    write(
        &config.join("wireplumber/wireplumber.conf.d/50-niruremote-desktop.conf"),
        WIREPLUMBER_FRAGMENT,
    )?;
    fs::create_dir_all(dir.join("audio/state")).map_err(|error| error.to_string())?;
    Ok(())
}

pub fn programs() -> Option<[std::path::PathBuf; 3]> {
    Some([
        crate::util::find_program("pipewire")?,
        crate::util::find_program("wireplumber")?,
        crate::util::find_program("pipewire-pulse")?,
    ])
}

pub fn describe(run: &Path) -> Audio {
    Audio {
        runtime_dir: run.display().to_string(),
        pipewire_remote: run.join("pipewire-0").display().to_string(),
        pulse_server: format!("unix:{}", run.join("pulse/native").display()),
        sink: SINK.into(),
        monitor: format!("{SINK}.monitor"),
    }
}
