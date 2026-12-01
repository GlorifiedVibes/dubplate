//! Which audio devices Dubplate uses: the main output and the headphone monitor. Remembered between runs.

use std::path::PathBuf;

use std::collections::BTreeMap;

use dubplate_engine::output::{ROUTE_MAIN, ROUTE_PHONES};
use dubplate_engine::MonitorTarget;
use serde::{Deserialize, Serialize};

/// What the Monitor picker holds. Kept apart from the engine's [`MonitorTarget`] so the file stays readable.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "device", rename_all = "snake_case")]
pub enum MonitorChoice {
    #[default]
    Off,
    /// Channels 3-4 of the output device.
    SameDevice,
    Device(String),
    /// Channels 3-4 of a second 4-channel device.
    DeviceChannels34(String),
}

impl MonitorChoice {
    pub fn target(&self) -> MonitorTarget {
        match self {
            MonitorChoice::Off => MonitorTarget::Off,
            MonitorChoice::SameDevice => MonitorTarget::SameDevice,
            MonitorChoice::Device(d) => MonitorTarget::Device(d.clone()),
            MonitorChoice::DeviceChannels34(d) => MonitorTarget::DeviceChannels34(d.clone()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSettings {
    /// None = the system default output.
    #[serde(default)]
    pub output: Option<String>,
    /// Old single sound delay correction: read once into [`delays`](Self::delays) for the main output.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra_delay_ms: i32,
    /// Frames per block to ask the sound card for; None = Dubplate's default, 0 = whatever the system picks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer_frames: Option<u32>,
    /// Prepare plays in the headphones whenever there are some, so it can carry on while a deck plays.
    #[serde(default)]
    pub prep_in_phones: bool,
    #[serde(default)]
    pub monitor: MonitorChoice,
    /// Milliseconds added to the delay Dubplate measures, for what the system does not report, per output (see
    /// [`route_key`](Self::route_key)). Positive: heard later than measured. Moves the playhead only, never the sound.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub delays: BTreeMap<String, i32>,
}

fn is_zero(v: &i32) -> bool {
    *v == 0
}

fn path() -> PathBuf {
    dubplate_engine::paths::config_dir().join("audio.toml")
}

impl AudioSettings {
    /// The name a route's delay is kept under: the device, and which channels of it. None for headphones when there
    /// is no monitor.
    pub fn route_key(&self, route: usize) -> Option<String> {
        let main = self.output.clone().unwrap_or_else(|| "system default".to_owned());
        if route == ROUTE_MAIN {
            return Some(main);
        }
        match &self.monitor {
            MonitorChoice::Off => None,
            MonitorChoice::SameDevice => Some(format!("{main}, channels 3-4")),
            MonitorChoice::Device(d) => Some(d.clone()),
            MonitorChoice::DeviceChannels34(d) => Some(format!("{d}, channels 3-4")),
        }
    }

    /// A route's device as people know it: `sysdefault:CARD=Mk2, channels 3-4` reads "Mk2, channels 3-4".
    pub fn route_label(&self, route: usize) -> Option<String> {
        let key = self.route_key(route)?;
        Some(match key.split_once("CARD=") {
            Some((_, rest)) => rest.to_owned(),
            None => key,
        })
    }

    /// The correction for a route, in milliseconds (0 when none is set).
    pub fn delay_ms(&self, route: usize) -> i32 {
        self.route_key(route).and_then(|k| self.delays.get(&k).copied()).unwrap_or(0)
    }

    pub fn set_delay_ms(&mut self, route: usize, ms: i32) {
        if let Some(k) = self.route_key(route) {
            self.delays.insert(k, ms.clamp(-200, 500));
        }
    }

    /// Hands the delays and block size to the engine (the block size takes effect when the audio next starts) and
    /// where Prepare plays to the mixer.
    pub fn apply_to_engine(&self, monitor: &dubplate_engine::MonitorControls) {
        use dubplate_engine::output;
        output::set_extra_delay_ms(ROUTE_MAIN, self.delay_ms(ROUTE_MAIN));
        output::set_extra_delay_ms(ROUTE_PHONES, self.delay_ms(ROUTE_PHONES));
        output::set_buffer_frames(self.buffer_frames.unwrap_or(output::DEFAULT_BUFFER_FRAMES));
        monitor.prep_in_phones.store(self.prep_in_phones, std::sync::atomic::Ordering::Relaxed);
    }

    /// True when going from this to `other` needs the audio restarted (a device or the block size changed); delays
    /// and where Prepare plays take effect at once.
    pub fn needs_restart(&self, other: &AudioSettings) -> bool {
        (&self.output, &self.monitor, self.buffer_frames) != (&other.output, &other.monitor, other.buffer_frames)
    }

    /// Moves the old single correction onto the main output's entry.
    fn upgraded(mut self) -> Self {
        if self.extra_delay_ms != 0 {
            let old = std::mem::take(&mut self.extra_delay_ms);
            if let Some(k) = self.route_key(ROUTE_MAIN) {
                self.delays.entry(k).or_insert(old);
            }
        }
        self
    }

    pub fn load() -> Self {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|s| toml::from_str::<Self>(&s).ok())
            .unwrap_or_default()
            .upgraded()
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(dubplate_engine::paths::config_dir());
        if let Ok(s) = toml::to_string_pretty(self) {
            let _ = std::fs::write(path(), s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_through_toml() {
        for monitor in [
            MonitorChoice::Off,
            MonitorChoice::SameDevice,
            MonitorChoice::Device("hw:1".into()),
            MonitorChoice::DeviceChannels34("hw:2".into()),
        ] {
            let mut s = AudioSettings {
                output: Some("sysdefault:CARD=Mk2".into()),
                monitor,
                buffer_frames: Some(256),
                prep_in_phones: true,
                ..Default::default()
            };
            s.set_delay_ms(ROUTE_MAIN, -12);
            s.set_delay_ms(ROUTE_PHONES, 40);
            let text = toml::to_string_pretty(&s).unwrap();
            assert_eq!(toml::from_str::<AudioSettings>(&text).unwrap(), s, "{text}");
        }
    }

    #[test]
    fn an_empty_or_old_file_means_defaults() {
        let s: AudioSettings = toml::from_str("").unwrap();
        assert_eq!(s, AudioSettings::default());
        assert_eq!(s.monitor.target(), MonitorTarget::Off);
        let old: AudioSettings = toml::from_str("output = \"hw:1\"\n[monitor]\nkind = \"off\"\n").unwrap();
        assert_eq!((old.delays.len(), old.buffer_frames, old.prep_in_phones), (0, None, false));
    }

    #[test]
    fn the_old_single_delay_becomes_the_main_outputs() {
        let text = "extra_delay_ms = 50\n\n[monitor]\nkind = \"device_channels34\"\ndevice = \"sysdefault:CARD=Mk2\"\n";
        let s = toml::from_str::<AudioSettings>(text).unwrap().upgraded();
        assert_eq!((s.delay_ms(ROUTE_MAIN), s.delay_ms(ROUTE_PHONES), s.extra_delay_ms), (50, 0, 0));
        assert!(!toml::to_string_pretty(&s).unwrap().contains("extra_delay_ms"));
    }

    #[test]
    fn each_output_keeps_its_own_delay() {
        let mut s = AudioSettings { monitor: MonitorChoice::DeviceChannels34("Mk2".into()), ..Default::default() };
        s.set_delay_ms(ROUTE_PHONES, 30);
        s.set_delay_ms(ROUTE_MAIN, 50);
        s.monitor = MonitorChoice::Device("USB phones".into());
        assert_eq!(s.delay_ms(ROUTE_PHONES), 0, "another headphone device starts from nothing");
        s.monitor = MonitorChoice::DeviceChannels34("Mk2".into());
        assert_eq!((s.delay_ms(ROUTE_MAIN), s.delay_ms(ROUTE_PHONES)), (50, 30), "and the Mk2's comes back");
        s.monitor = MonitorChoice::Off;
        s.set_delay_ms(ROUTE_PHONES, 99);
        assert_eq!(s.delay_ms(ROUTE_PHONES), 0, "no headphones, nothing to set");
    }

    #[test]
    fn devices_read_as_people_know_them() {
        let s = AudioSettings {
            monitor: MonitorChoice::DeviceChannels34("sysdefault:CARD=Mk2".into()),
            ..Default::default()
        };
        assert_eq!(s.route_label(ROUTE_PHONES).as_deref(), Some("Mk2, channels 3-4"));
        assert_eq!(s.route_label(ROUTE_MAIN).as_deref(), Some("system default"));
    }

    #[test]
    fn delays_and_where_prepare_plays_need_no_restart() {
        let a = AudioSettings::default();
        let mut b = AudioSettings { prep_in_phones: true, ..a.clone() };
        b.set_delay_ms(ROUTE_MAIN, 30);
        assert!(!a.needs_restart(&b));
        assert!(a.needs_restart(&AudioSettings { output: Some("hw:1".into()), ..a.clone() }));
        assert!(a.needs_restart(&AudioSettings { buffer_frames: Some(0), ..a.clone() }));
    }
}
