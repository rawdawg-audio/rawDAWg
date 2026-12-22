//! Per-user preferences (OS config dir). Never required to open a project.

use rawdawg_midi::VelocityAdjust;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Preferences {
    pub audio_device_id: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub buffer_frames: Option<u32>,
    #[serde(default)]
    pub midi_enabled: Vec<String>,
    /// The velocity setting of each MIDI input device that has one, by
    /// `MidiDeviceInfo::key` (ADR 0023). A device at the default has no entry.
    #[serde(default)]
    pub midi_velocity: BTreeMap<String, MidiVelocityPref>,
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
    /// Browser favorites: asset ids and effect type ids.
    #[serde(default)]
    pub favorites: Vec<String>,
    /// The folder the last Save As went to (where the next one starts for a new project).
    #[serde(default)]
    pub last_save_folder: Option<PathBuf>,
}

/// A device's velocity setting as the file holds it. Whatever numbers it holds,
/// [`MidiVelocityPref::adjust`] makes a valid setting of them.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MidiVelocityPref {
    #[serde(default = "default_multiplier")]
    pub multiplier: f32,
    /// Wider than a velocity, so a number out of range does not make the whole file unreadable.
    #[serde(default)]
    pub fixed: Option<i64>,
}

impl MidiVelocityPref {
    pub fn adjust(self) -> VelocityAdjust {
        VelocityAdjust::new(self.multiplier, self.fixed.map(|v| v.clamp(0, 127) as u8))
    }
}

impl From<VelocityAdjust> for MidiVelocityPref {
    fn from(a: VelocityAdjust) -> Self {
        Self { multiplier: a.multiplier(), fixed: a.fixed().map(i64::from) }
    }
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
            midi_velocity: BTreeMap::new(),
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
    /// Keep a device's velocity setting (none for the default).
    pub fn set_midi_velocity(&mut self, key: &str, adjust: VelocityAdjust) {
        if adjust.is_default() {
            self.midi_velocity.remove(key);
        } else {
            self.midi_velocity.insert(key.to_owned(), adjust.into());
        }
    }

    pub fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("", "", rawdawg_types::PACKAGE_NAME).map(|d| d.config_dir().join("preferences.json"))
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else { return Self::default() };
        let mut prefs: Self = match std::fs::read(&p) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                log::warn!("preferences unreadable ({e}); using defaults");
                Self::default()
            }),
            Err(_) => Self::default(),
        };
        prefs.normalize_recent();
        prefs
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

    #[test]
    fn velocity_settings_round_trip_and_older_preferences_load() {
        let mut prefs = Preferences::default();
        let (soft, organ) = (VelocityAdjust::new(1.85, None), VelocityAdjust::new(2.0, Some(100)));
        prefs.set_midi_velocity("Soft keys", soft);
        prefs.set_midi_velocity("Organ", organ);
        prefs.set_midi_velocity("Plain", VelocityAdjust::default());
        let json = serde_json::to_string(&prefs).unwrap();
        let back: Preferences = serde_json::from_str(&json).unwrap();
        assert_eq!(back, prefs);
        assert_eq!(back.midi_velocity.iter().map(|(k, v)| (k.as_str(), v.adjust())).collect::<Vec<_>>(), [("Organ", organ), ("Soft keys", soft)]);
        // back at the default: no entry left behind
        prefs.set_midi_velocity("Organ", VelocityAdjust::default());
        assert_eq!(prefs.midi_velocity.keys().collect::<Vec<_>>(), ["Soft keys"]);
        // a file from before the setting existed
        let mut old: serde_json::Value = serde_json::from_str(&json).unwrap();
        old.as_object_mut().unwrap().remove("midi_velocity").expect("written");
        old["typing_octave"] = 2.into();
        let old: Preferences = serde_json::from_value(old).unwrap();
        assert!(old.midi_velocity.is_empty());
        assert_eq!(old.typing_octave, 2);
    }

    #[test]
    fn velocity_settings_out_of_range_are_made_valid_and_cost_no_other_preference() {
        let mut json = serde_json::to_value(Preferences { typing_octave: 2, ..Preferences::default() }).unwrap();
        json["midi_velocity"] = serde_json::json!({ "a": { "multiplier": 90, "fixed": 300 }, "b": { "multiplier": -1, "fixed": -5 }, "c": {} });
        let prefs: Preferences = serde_json::from_value(json).unwrap();
        let got: Vec<_> = prefs.midi_velocity.values().map(|v| (v.adjust().multiplier(), v.adjust().fixed())).collect();
        assert_eq!(got, [(4.0, Some(127)), (0.25, None), (1.0, None)]);
        assert_eq!(prefs.typing_octave, 2);
    }
}
