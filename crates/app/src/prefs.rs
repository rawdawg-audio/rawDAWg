//! Per-user preferences (OS config dir). Never required to open a project.

use rawdawg_midi::{SavedVelocity, VelocityAdjust};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Preferences {
    pub audio_device_id: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub buffer_frames: Option<u32>,
    #[serde(default)]
    pub midi_enabled: Vec<String>,
    /// The velocity settings of the MIDI input devices (ADR 0023,
    /// `MidiInputManager::saved_velocities`).
    #[serde(default, deserialize_with = "readable_velocities")]
    pub midi_velocity: Vec<MidiVelocityPref>,
    #[serde(default)]
    pub typing_octave: i32,
    #[serde(default = "default_velocity")]
    pub typing_velocity: f32,
    #[serde(default)]
    pub recent_projects: Vec<PathBuf>,
    /// Count-in before recording, in bars (0 = none).
    #[serde(default = "default_count_in")]
    pub count_in_bars: u32,
    /// Recording offset in milliseconds (positive = recorded notes are moved earlier).
    #[serde(default)]
    pub record_offset_ms: f32,
    /// Open an input device for recording (off until the owner enables it).
    #[serde(default)]
    pub input_enabled: bool,
    pub input_device_id: Option<String>,
    #[serde(default)]
    pub input_channels: rawdawg_audio_io::capture::InputChannels,
    /// Route the live input into the mixer (off by default; beware of feedback).
    #[serde(default)]
    pub monitor_input: bool,
    /// Favorites: asset ids, effect type ids and factory presets (`preset:<name>`).
    #[serde(default)]
    pub favorites: Vec<String>,
    /// The folder the last Save As went to (where the next one starts for a new project).
    #[serde(default)]
    pub last_save_folder: Option<PathBuf>,
}

/// A device's velocity setting as the file holds it. Whatever numbers it holds,
/// [`SavedVelocity::from`] makes a valid setting of them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MidiVelocityPref {
    pub name: String,
    /// The port, where it identifies the device (`SavedVelocity::port`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(default = "default_multiplier")]
    pub multiplier: f32,
    #[serde(default, deserialize_with = "any_velocity")]
    pub fixed: Option<u8>,
}

impl From<&MidiVelocityPref> for SavedVelocity {
    fn from(p: &MidiVelocityPref) -> Self {
        Self { name: p.name.clone(), port: p.port.clone(), adjust: VelocityAdjust::new(p.multiplier, p.fixed) }
    }
}

impl From<SavedVelocity> for MidiVelocityPref {
    fn from(s: SavedVelocity) -> Self {
        Self { name: s.name, port: s.port, multiplier: s.adjust.multiplier(), fixed: s.adjust.fixed() }
    }
}

/// A fixed velocity out of any number, however far out of range.
fn any_velocity<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
    // (a float `as` an integer saturates)
    Ok(Option::<f64>::deserialize(d)?.map(|v| (v.round() as u8).min(127)))
}

/// The entries that can be read; the others are left out. Each is taken from the file as text
/// first, so nothing in one, not even a number no type holds, costs the other preferences.
fn readable_velocities<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<MidiVelocityPref>, D::Error> {
    let entries = Box::<RawValue>::deserialize(d)?;
    let entries: Vec<Box<RawValue>> = serde_json::from_str(entries.get()).unwrap_or_else(|e| {
        log::warn!("MIDI velocity settings unreadable ({e}); left out");
        Vec::new()
    });
    let read = |entry: &RawValue| serde_json::from_str(entry.get()).map_err(|e| log::warn!("a MIDI velocity setting is unreadable ({e}); left out")).ok();
    Ok(entries.iter().filter_map(|e| read(e)).collect())
}

fn default_multiplier() -> f32 {
    1.0
}

fn default_count_in() -> u32 {
    1
}

fn default_velocity() -> f32 {
    0.8
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            audio_device_id: None,
            sample_rate_hz: None,
            buffer_frames: None,
            midi_enabled: vec![],
            midi_velocity: vec![],
            typing_octave: 0,
            typing_velocity: default_velocity(),
            recent_projects: vec![],
            count_in_bars: 1,
            record_offset_ms: 0.0,
            input_enabled: false,
            input_device_id: None,
            input_channels: rawdawg_audio_io::capture::InputChannels::default(),
            monitor_input: false,
            favorites: Vec::new(),
            last_save_folder: None,
        }
    }
}

impl Preferences {
    pub fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("", "", rawdawg_types::PACKAGE_NAME).map(|d| d.config_dir().join("preferences.json"))
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else { return Self::default() };
        let mut prefs: Self = match std::fs::read(&p) {
            Ok(bytes) => Self::read(&bytes),
            Err(_) => Self::default(),
        };
        prefs.normalize_recent();
        prefs
    }

    fn read(bytes: &[u8]) -> Self {
        serde_json::from_slice(bytes).unwrap_or_else(|e| {
            log::warn!("preferences unreadable ({e}); using defaults");
            Self::default()
        })
    }

    pub fn save(&self) -> Result<(), String> {
        let p = Self::path().ok_or("no config directory available")?;
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
    }

    /// Put a project first in the recent list, as an absolute path (a relative one would only
    /// open again from the folder rawDAWg was started in).
    pub fn remember_project(&mut self, path: PathBuf) {
        let path = absolute(&path);
        self.recent_projects.retain(|p| p != &path);
        self.recent_projects.insert(0, path);
        self.recent_projects.truncate(10);
    }

    /// Entries saved before paths were made absolute: keep the ones that still resolve from here
    /// (as absolute paths), drop the ones that cannot be found.
    pub fn normalize_recent(&mut self) {
        let mut seen = Vec::new();
        for p in std::mem::take(&mut self.recent_projects) {
            let p = if p.is_absolute() {
                p
            } else if p.exists() {
                absolute(&p)
            } else {
                continue;
            };
            if !seen.contains(&p) {
                seen.push(p);
            }
        }
        self.recent_projects = seen;
    }
}

/// `path` as an absolute path (relative to the current folder), with `.` and `..` folded so one
/// folder has one spelling in the recent list. A `..` after a symbolic link is kept (and every
/// one after it): the system resolves it against the link's target, not the folder holding it.
pub fn absolute(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    let mut literal = false;
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir if !literal && !std::fs::symlink_metadata(&out).is_ok_and(|m| m.file_type().is_symlink()) => {
                out.pop();
            }
            Component::ParentDir => {
                literal = true;
                out.push("..");
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(prefs: &Preferences) -> Vec<SavedVelocity> {
        prefs.midi_velocity.iter().map(SavedVelocity::from).collect()
    }

    #[test]
    fn velocity_settings_round_trip_and_older_preferences_load() {
        let kept = vec![
            SavedVelocity { name: "Keys".into(), port: None, adjust: VelocityAdjust::new(1.85, None) },
            SavedVelocity { name: "Keys".into(), port: Some(r"\\?\usb#vid_1".into()), adjust: VelocityAdjust::new(2.0, Some(100)) },
            SavedVelocity { name: "Keys".into(), port: None, adjust: VelocityAdjust::default() },
        ];
        let prefs = Preferences { typing_octave: 2, midi_velocity: kept.iter().cloned().map(Into::into).collect(), ..Preferences::default() };
        let json = serde_json::to_vec_pretty(&prefs).unwrap();
        let back = Preferences::read(&json);
        assert_eq!(back, prefs);
        assert_eq!(saved(&back), kept, "in order, those of one name each on its own");
        // a file from before the setting existed
        let mut old: serde_json::Value = serde_json::from_slice(&json).unwrap();
        old.as_object_mut().unwrap().remove("midi_velocity").expect("written");
        let old = Preferences::read(&serde_json::to_vec(&old).unwrap());
        assert!(old.midi_velocity.is_empty());
        assert_eq!(old.typing_octave, 2);
    }

    /// A whole preferences file with `velocities` in it, as the app reads it.
    fn read_with(velocities: &str) -> Preferences {
        let mut json = serde_json::to_value(Preferences { typing_octave: 2, midi_enabled: vec!["24:0".into()], input_enabled: true, ..Preferences::default() }).unwrap();
        json["midi_velocity"] = "HERE".into();
        let prefs = Preferences::read(json.to_string().replace("\"HERE\"", velocities).as_bytes());
        assert_eq!((prefs.typing_octave, &prefs.midi_enabled[..], prefs.input_enabled), (2, &["24:0".to_owned()][..], true), "the other preferences, with {velocities}");
        prefs
    }

    #[test]
    fn velocity_settings_out_of_range_are_made_valid_and_cost_no_other_preference() {
        // review 6471695056 of PR #99: 2⁶³ fitted no integer type of the entry, and every
        // preference was lost with it
        for (numbers, want) in [
            (r#""multiplier": 90, "fixed": 300"#, (4.0, Some(127))),
            (r#""multiplier": -1, "fixed": -5"#, (0.25, None)),
            (r#""fixed": 9223372036854775808"#, (1.0, Some(127))),
            (r#""fixed": -9223372036854775809"#, (1.0, None)),
            (r#""fixed": 1e300"#, (1.0, Some(127))),
            (r#""fixed": null"#, (1.0, None)),
        ] {
            let prefs = read_with(&format!(r#"[{{ "name": "Keys", {numbers} }}]"#));
            let got: Vec<_> = saved(&prefs).iter().map(|s| (s.adjust.multiplier(), s.adjust.fixed())).collect();
            assert_eq!(got, [want], "{numbers}");
        }
    }

    #[test]
    fn a_velocity_setting_that_cannot_be_read_costs_only_itself() {
        for bad in [r#"{ "name": "Bad", "fixed": 1e999 }"#, r#"{ "name": "Bad", "multiplier": "loud" }"#, r#"{ "multiplier": 2 }"#, "7", "null"] {
            let prefs = read_with(&format!(r#"[{bad}, {{ "name": "Good", "multiplier": 2 }}]"#));
            assert_eq!(saved(&prefs), [SavedVelocity { name: "Good".into(), port: None, adjust: VelocityAdjust::new(2.0, None) }], "beside {bad}");
        }
        for none in ["null", "3", r#"{ "Keys": { "multiplier": 2 } }"#] {
            assert!(read_with(none).midi_velocity.is_empty(), "{none}");
        }
    }
}
