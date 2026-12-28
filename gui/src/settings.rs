//! The settings and their file. GTK and Slint use the same one, so that the user can change from
//! one to the other.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cli::Encoder;
use crate::i18n::tr;

const AUTO: &str = "auto";

/// Something to set, in the order of the dialog.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Setting {
    Fps,
    Zoom,
    Bitrate,
    Latency,
    Encoder,
}

/// What a setting can be.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub label: String,
    /// As `uxcast cast` takes it.
    pub value: String,
}

/// The file. What is missing has its default; what this version does not know stays there.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Settings {
    fps: String,
    zoom: String,
    bitrate: String,
    latency: String,
    encoder: String,
    #[serde(flatten)]
    others: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fps: "30".into(),
            zoom: "fit".into(),
            bitrate: "6000".into(),
            latency: "100".into(),
            encoder: AUTO.into(),
            others: Map::new(),
        }
    }
}

impl Setting {
    pub const ALL: [Setting; 5] = [
        Setting::Fps,
        Setting::Zoom,
        Setting::Bitrate,
        Setting::Latency,
        Setting::Encoder,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Setting::Fps => tr("Frames per second"),
            Setting::Zoom => tr("Scaling"),
            Setting::Bitrate => tr("Bit rate (Mbit/s)"),
            Setting::Latency => tr("Latency (ms)"),
            Setting::Encoder => tr("Video encoder"),
        }
    }

    /// `encoders`: those of this computer.
    fn choices(self, encoders: &[Encoder]) -> Vec<Choice> {
        let choice = |label: &str, value: &str| Choice {
            label: label.into(),
            value: value.into(),
        };
        match self {
            Setting::Fps => ["30", "50", "60"].map(|n| choice(n, n)).into(),
            Setting::Zoom => vec![
                choice(tr("Fit (black bars)"), "fit"),
                choice(tr("Fill (cuts off edges)"), "fill"),
                choice(tr("Stretch (distorts)"), "stretch"),
            ],
            Setting::Bitrate => [
                ("3", "3000"),
                ("6", "6000"),
                ("10", "10000"),
                ("15", "15000"),
            ]
            .map(|(label, value)| choice(label, value))
            .into(),
            Setting::Latency => ["50", "100", "200", "400"].map(|n| choice(n, n)).into(),
            Setting::Encoder => [choice(tr("Automatic"), AUTO)]
                .into_iter()
                .chain(encoders.iter().map(|e| choice(&e.label, &e.name)))
                .collect(),
        }
    }
}

impl Settings {
    /// Those of the last time; the defaults if there are none.
    pub fn load() -> Self {
        path().map_or_else(Self::default, |path| Self::read(&path))
    }

    fn read(path: &Path) -> Self {
        let text = fs::read_to_string(path).unwrap_or_default();
        let mut read: Self = serde_json::from_str(&text).unwrap_or_default();
        // An encoder may be gone only for now
        for setting in Setting::ALL.into_iter().filter(|&s| s != Setting::Encoder) {
            let value = read.get(setting);
            if !setting.choices(&[]).iter().any(|c| c.value == value) {
                let default = Self::default();
                read.put(setting, default.get(setting));
            }
        }
        read
    }

    fn get(&self, setting: Setting) -> &str {
        match setting {
            Setting::Fps => &self.fps,
            Setting::Zoom => &self.zoom,
            Setting::Bitrate => &self.bitrate,
            Setting::Latency => &self.latency,
            Setting::Encoder => &self.encoder,
        }
    }

    fn put(&mut self, setting: Setting, value: &str) {
        *match setting {
            Setting::Fps => &mut self.fps,
            Setting::Zoom => &mut self.zoom,
            Setting::Bitrate => &mut self.bitrate,
            Setting::Latency => &mut self.latency,
            Setting::Encoder => &mut self.encoder,
        } = value.into();
    }

    /// What `setting` can be, and which one of them it is.
    pub fn choices(&self, setting: Setting, encoders: &[Encoder]) -> (Vec<Choice>, usize) {
        let mut all = setting.choices(encoders);
        let value = self.get(setting);
        let place = all.iter().position(|c| c.value == value);
        let place = place.unwrap_or_else(|| {
            // An encoder that is gone: show what is set
            all.push(Choice {
                label: value.into(),
                value: value.into(),
            });
            all.len() - 1
        });
        (all, place)
    }

    /// Change a setting and keep it for the next time.
    pub fn set(&mut self, setting: Setting, value: &str) -> Result<(), String> {
        if self.get(setting) == value {
            return Ok(());
        }
        self.put(setting, value);
        let path = path().ok_or("no home directory")?;
        self.write(&path)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    fn write(&self, path: &Path) -> std::io::Result<()> {
        if let Some(folder) = path.parent() {
            create_private(folder)?;
        }
        // The file may be a link, e.g. into a repository of dotfiles
        let path = fs::canonicalize(path).unwrap_or(path.into());
        let new = path.with_extension("new");
        fs::write(&new, serde_json::to_string_pretty(self)? + "\n")?;
        fs::rename(&new, &path)
    }

    /// The parameters of `uxcast cast`.
    pub fn args(&self) -> Vec<String> {
        let option = |setting| match setting {
            Setting::Fps => "--fps",
            Setting::Zoom => "--zoom",
            Setting::Bitrate => "--bitrate",
            Setting::Latency => "--latency",
            Setting::Encoder => "--encoder",
        };
        Setting::ALL
            .iter()
            .flat_map(|&s| [option(s).into(), self.get(s).into()])
            .collect()
    }
}

/// In the folder of `uxcast`, see `src/trust.rs` there.
fn path() -> Option<PathBuf> {
    let absolute = |variable| {
        std::env::var_os(variable)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let config = if cfg!(windows) {
        absolute("APPDATA")
    } else {
        absolute("XDG_CONFIG_HOME").or_else(|| Some(absolute("HOME")?.join(".config")))
    };
    Some(config?.join("uxcast").join("gui.json"))
}

/// As `uxcast` does: its key will be in there, too.
fn create_private(folder: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file for one test, in a folder of its own.
    fn file(test: &str) -> PathBuf {
        let folder = format!("uxcast-gui-{}-{test}", std::process::id());
        std::env::temp_dir().join(folder).join("gui.json")
    }

    fn read(test: &str, text: &str) -> Settings {
        let path = file(test);
        create_private(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        let settings = Settings::read(&path);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
        settings
    }

    #[test]
    fn what_is_written_can_be_read() {
        let path = file("write");
        assert_eq!(Settings::read(&path), Settings::default());
        let mut settings = Settings::default();
        settings.put(Setting::Fps, "50");
        settings.put(Setting::Zoom, "stretch");
        settings.put(Setting::Bitrate, "10000");
        settings.put(Setting::Latency, "200");
        settings.put(Setting::Encoder, "x264");
        settings.others.insert("newer".into(), Value::Bool(true));
        for _ in 0..2 {
            settings.write(&path).unwrap();
            assert_eq!(Settings::read(&path), settings);
        }
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(
            settings.args().join(" "),
            "--fps 50 --zoom stretch --bitrate 10000 --latency 200 --encoder x264"
        );
    }

    #[test]
    fn anything_may_be_in_the_file() {
        let default = Settings::default();
        assert_eq!(read("empty", ""), default);
        assert_eq!(read("list", "[1]"), default);
        assert_eq!(read("values", r#"{"fps":"1000","zoom":""}"#), default);
        assert_eq!(read("rate", r#"{"bitrate":"6","latency":"-1"}"#), default);
        let some = read("some", r#"{"zoom":"fill"}"#);
        assert_eq!((some.get(Setting::Zoom), &*some.fps), ("fill", "30"));
    }

    #[test]
    fn an_encoder_that_is_gone_is_still_shown() {
        let encoders = [Encoder {
            name: "va".into(),
            label: "VA-API".into(),
        }];
        let mut settings = Settings::default();
        let (all, place) = settings.choices(Setting::Encoder, &encoders);
        assert_eq!((all.len(), place), (2, 0));
        settings.put(Setting::Encoder, "nvenc");
        let (all, place) = settings.choices(Setting::Encoder, &encoders);
        assert_eq!((all.len(), place), (3, 2));
        assert_eq!(all[2].value, "nvenc");
    }
}
