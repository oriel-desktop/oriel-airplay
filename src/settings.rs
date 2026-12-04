//! What is kept from one run to the next.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::audio::Source;
use crate::encode::Quality;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, rename_all = "kebab-case")]
pub struct Settings {
    /// Pictures a second.
    pub fps: u32,
    /// Bits a second.
    pub bitrate: u32,
    /// The tallest picture sent; a larger screen is scaled down.
    pub max_height: u32,
    /// Encoding on the GPU, where it can be done.
    pub hardware: bool,
    /// Sending the sound as well.
    pub audio: bool,
    /// What to read sound from: an input of FFmpeg's, and a name for it.
    pub audio_input: String,
    pub audio_source: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fps: 30,
            bitrate: 8_000_000,
            max_height: 1080,
            hardware: true,
            audio: true,
            audio_input: "pulse".to_owned(),
            audio_source: "@DEFAULT_MONITOR@".to_owned(),
        }
    }
}

impl Settings {
    /// What is in the file, or the defaults if that cannot be read.
    pub fn load(path: &Path) -> Self {
        let text = std::fs::read_to_string(path);
        let settings = text.ok().and_then(|text| serde_json::from_str(&text).ok());
        settings.unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).expect("settings are plain data");
        std::fs::write(path, text)
    }

    pub fn quality(&self) -> Quality {
        Quality {
            fps: self.fps,
            bitrate: self.bitrate,
            max_height: self.max_height,
            hardware: self.hardware,
        }
    }

    /// Where sound comes from, if it is wanted.
    pub fn sound(&self) -> Option<Source> {
        self.audio.then(|| Source {
            input: self.audio_input.clone(),
            name: self.audio_source.clone(),
        })
    }
}

/// `$XDG_CONFIG_HOME`, or where that is by default.
pub fn config_directory() -> PathBuf {
    if let Some(path) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config")
}

/// The name a receiver may show for this machine.
pub fn machine_name() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_left_out_of_the_file_is_the_default() {
        let settings: Settings = serde_json::from_str(r#"{"fps": 60}"#).unwrap();
        assert_eq!(settings.fps, 60);
        assert_eq!(settings.max_height, Settings::default().max_height);
    }
}
