//! App-level state that outlives the window: the engine, persisted config,
//! device lists and presets. Lives in an `Entity<AppState>` held by a Global.

use engine::devices::{self, DeviceInfo, Dir, Role};
use engine::{ChainConfig, DeviceSel, Engine, EngineConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    pub engine: EngineConfig,
    #[serde(default)]
    pub preset: Option<String>,
    /// Last preset used per input device id; switching mics loads it back.
    #[serde(default)]
    pub device_presets: BTreeMap<String, String>,
    /// Last window position/size, restored on open.
    #[serde(default)]
    pub window: Option<SavedWindow>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SavedWindow {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub maximized: bool,
}

pub struct AppState {
    pub engine: Engine,
    pub config: AppConfig,
    pub inputs: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
    pub presets: Vec<String>,
    /// Preview mode: synthetic engine, nothing is written to disk.
    pub preview: bool,
    /// File to import once the window opens (from the command line).
    pub pending_import: Option<PathBuf>,
    dirty_since: Option<Instant>,
}

fn data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| ".".into());
    base.join("winfx")
}

fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn recordings_dir() -> PathBuf {
    data_dir().join("recordings")
}

/// "2026-11-11 19-42-05" in local time.
pub fn local_timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

fn presets_dir() -> PathBuf {
    data_dir().join("presets")
}

pub fn is_cable(d: &DeviceInfo) -> bool {
    d.name.contains("VB-Audio")
}

impl AppState {
    pub fn load(preview: bool) -> Self {
        let saved: Option<AppConfig> =
            std::fs::read_to_string(config_path()).ok().and_then(|s| serde_json::from_str(&s).ok());
        let first_run = saved.is_none();
        let mut config = saved.unwrap_or(AppConfig {
            engine: EngineConfig::default(),
            preset: None,
            device_presets: BTreeMap::new(),
            window: None,
        });
        let first_run = first_run && !preview;
        // Dev aid for screenshots: preview direct mode without touching the saved config.
        if preview && std::env::var_os("WINFX_DIRECT").is_some() {
            config.engine.direct = true;
        }

        let mut s = AppState {
            engine: if preview {
                Engine::start_preview(config.engine.clone())
            } else {
                Engine::start(config.engine.clone())
            },
            config: config.clone(),
            inputs: vec![],
            outputs: vec![],
            presets: vec![],
            preview,
            pending_import: std::env::args_os().skip(1).map(PathBuf::from).find(|p| {
                p.is_file()
                    && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json") || e.eq_ignore_ascii_case("txt"))
            }),
            dirty_since: None,
        };
        s.refresh_devices();
        s.refresh_presets();

        if (first_run || config.engine.input == DeviceSel::Default)
            && let Some(mic) = s.guess_mic()
        {
            config.engine.input = DeviceSel::device(&mic);
            s.config = config;
            s.engine.set_config(s.config.engine.clone());
            s.save();
        }
        if first_run {
            let _ = std::fs::create_dir_all(presets_dir());
            if s.presets.is_empty() {
                let starters = ChainConfig::starters();
                for (name, chain) in &starters {
                    s.config.engine.chain = chain.clone();
                    s.save_preset(name);
                }
                let (name, chain) = starters.into_iter().next().unwrap();
                s.config.preset = Some(name.into());
                s.set_chain(chain);
            }
            // New installs start in direct mode (set up from the Output card).
            if !s.preview {
                s.set_engine_config(|c| c.direct = true);
            }
            s.save();
        }
        // Restore the preset last used on this mic (no-op when it already is).
        s.load_remembered_preset();
        s
    }

    /// Default input that isn't the cable or a loopback; prefer the Windows default.
    fn guess_mic(&self) -> Option<DeviceInfo> {
        let ok = |d: &DeviceInfo| d.active && !is_cable(d) && !d.name.starts_with("Loop-back");
        devices::default_device(Dir::Input, Role::Console)
            .filter(ok)
            .or_else(|| self.inputs.iter().find(|d| ok(d)).cloned())
    }

    pub fn refresh_devices(&mut self) {
        self.inputs = devices::list(Dir::Input).unwrap_or_default().into_iter().filter(|d| d.active).collect();
        self.outputs = devices::list(Dir::Output).unwrap_or_default().into_iter().filter(|d| d.active).collect();
    }

    pub fn refresh_presets(&mut self) {
        let mut names: Vec<String> = std::fs::read_dir(presets_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension()? != "json" {
                    return None;
                }
                Some(p.file_stem()?.to_string_lossy().into_owned())
            })
            .collect();
        names.sort_by_key(|n| n.to_lowercase());
        self.presets = names;
    }

    pub fn chain(&self) -> &ChainConfig {
        &self.config.engine.chain
    }

    /// Apply an edited chain live and schedule a save.
    pub fn set_chain(&mut self, chain: ChainConfig) {
        self.config.engine.chain = chain;
        self.engine.set_chain(self.config.engine.chain.clone());
        self.dirty_since.get_or_insert_with(Instant::now);
    }

    /// Apply device/stream settings (restarts audio) and save now.
    pub fn set_engine_config(&mut self, f: impl FnOnce(&mut EngineConfig)) {
        f(&mut self.config.engine);
        self.engine.set_config(self.config.engine.clone());
        self.save();
    }

    /// Key for the current input device (stable MMDevice id), for per-device presets.
    fn current_input_key(&self) -> Option<String> {
        match &self.config.engine.input {
            DeviceSel::Device { id, .. } => Some(id.clone()),
            DeviceSel::Default => devices::default_device(Dir::Input, Role::Console).map(|d| d.id),
        }
    }

    /// Record the current preset as this mic's dedicated preset.
    fn remember_current_preset(&mut self) {
        if let (Some(key), Some(preset)) = (self.current_input_key(), self.config.preset.clone()) {
            self.config.device_presets.insert(key, preset);
        }
    }

    /// Load the preset last used on the current input, if it differs from the
    /// active one (an edited chain under the same preset name is kept).
    pub fn load_remembered_preset(&mut self) -> bool {
        let name = self.current_input_key().and_then(|key| self.config.device_presets.get(&key).cloned());
        match name {
            Some(name) if self.config.preset.as_deref() != Some(name.as_str()) => self.load_preset(&name),
            _ => false,
        }
    }

    /// Switch input mic, remembering the outgoing mic's preset and loading the
    /// incoming mic's dedicated preset when it has one. Returns whether a
    /// preset was loaded.
    pub fn set_input(&mut self, device: &DeviceInfo) -> bool {
        if matches!(&self.config.engine.input, DeviceSel::Device { id, .. } if id == &device.id) {
            return false;
        }
        self.remember_current_preset();
        self.config.engine.input = DeviceSel::device(device);
        self.engine.set_config(self.config.engine.clone());
        let loaded = self.load_remembered_preset();
        self.save();
        loaded
    }

    /// Monitor on/off or device change: restarts only the monitor stream.
    pub fn set_monitor(&mut self, f: impl FnOnce(&mut engine::MonitorConfig)) {
        f(&mut self.config.engine.monitor);
        self.engine.set_monitor(self.config.engine.monitor.clone());
        self.save();
    }

    pub fn set_monitor_volume(&mut self, db: f32) {
        self.config.engine.monitor.volume_db = db;
        self.engine.set_monitor_volume(db);
        self.dirty_since.get_or_insert_with(Instant::now);
    }

    /// Playback devices usable for monitoring (not the cable).
    pub fn monitor_outputs(&self) -> Vec<DeviceInfo> {
        self.outputs.iter().filter(|d| !is_cable(d)).cloned().collect()
    }

    pub fn save_if_dirty(&mut self) {
        if self.dirty_since.is_some_and(|t| t.elapsed() > Duration::from_millis(750)) {
            self.save();
        }
    }

    pub fn save(&mut self) {
        self.dirty_since = None;
        if self.preview {
            return;
        }
        let _ = std::fs::create_dir_all(data_dir());
        if let Ok(json) = serde_json::to_string_pretty(&self.config) {
            let tmp = config_path().with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, config_path());
            }
        }
    }

    pub fn save_preset(&mut self, name: &str) {
        if self.preview {
            return;
        }
        let _ = std::fs::create_dir_all(presets_dir());
        if let Ok(json) = serde_json::to_string_pretty(self.chain()) {
            let _ = std::fs::write(presets_dir().join(format!("{}.json", sanitize(name))), json);
        }
        self.config.preset = Some(sanitize(name));
        self.remember_current_preset();
        self.refresh_presets();
        self.save();
    }

    pub fn load_preset(&mut self, name: &str) -> bool {
        let Some(chain) = std::fs::read_to_string(presets_dir().join(format!("{name}.json")))
            .ok()
            .and_then(|s| serde_json::from_str::<ChainConfig>(&s).ok())
        else {
            return false;
        };
        self.config.preset = Some(name.to_owned());
        self.remember_current_preset();
        self.set_chain(chain);
        self.save();
        true
    }

    /// Import an EasyEffects preset (becomes a new preset, then loaded) or an
    /// Equalizer APO / AutoEQ file (replaces the EQ in the current chain).
    pub fn import_file(&mut self, path: &std::path::Path) -> Result<ImportOutcome, String> {
        use engine::import::{Imported, import};
        let text = std::fs::read_to_string(path).map_err(|e| format!("couldn't read the file: {e}"))?;
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Imported".into());
        match import(&text)? {
            Imported::Chain(chain, report) => {
                let name = self.unique_preset_name(&sanitize(&stem));
                self.set_chain(chain);
                self.save_preset(&name); // writes it and selects it
                self.config.preset = Some(name.clone());
                self.save();
                Ok(ImportOutcome { title: format!("Imported \"{name}\""), report })
            }
            Imported::Eq(eq, report) => {
                let mut chain = self.chain().clone();
                let bands = eq.bands.len();
                match chain.slots.iter_mut().find(|s| matches!(s.effect, engine::EffectConfig::Eq(_))) {
                    Some(slot) => {
                        slot.effect = engine::EffectConfig::Eq(eq);
                        slot.bypass = false;
                    }
                    None => {
                        let id = chain.next_id();
                        // After any leading filters, before dynamics.
                        let at = chain
                            .slots
                            .iter()
                            .position(|s| !matches!(s.effect, engine::EffectConfig::Filter(_)))
                            .unwrap_or(chain.slots.len());
                        chain
                            .slots
                            .insert(at, engine::EffectSlot { id, bypass: false, effect: engine::EffectConfig::Eq(eq) });
                    }
                }
                self.set_chain(chain);
                Ok(ImportOutcome { title: format!("Loaded {bands}-band EQ from \"{stem}\""), report })
            }
        }
    }

    fn unique_preset_name(&self, base: &str) -> String {
        if !self.presets.iter().any(|p| p == base) {
            return base.to_owned();
        }
        (2..).map(|n| format!("{base} ({n})")).find(|n| !self.presets.contains(n)).unwrap()
    }
}

pub struct ImportOutcome {
    pub title: String,
    pub report: engine::import::ImportReport,
}

impl ImportOutcome {
    /// One readable paragraph for the notice.
    pub fn summary(&self) -> String {
        let r = &self.report;
        let mut parts = vec![];
        if !r.mapped.is_empty() {
            parts.push(format!("Imported: {}.", r.mapped.join(", ")));
        }
        if !r.approximated.is_empty() {
            parts.push(format!("Approximated: {}.", r.approximated.join("; ")));
        }
        if !r.skipped.is_empty() {
            parts.push(format!("Not supported, skipped: {}.", r.skipped.join(", ")));
        }
        parts.join(" ")
    }
}

fn sanitize(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_alphanumeric() || " -_()".contains(c) { c } else { '_' }).collect();
    let s = s.trim().to_owned();
    if s.is_empty() { "Preset".into() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_config_without_device_presets_deserializes() {
        let mut cfg = AppConfig {
            engine: EngineConfig::default(),
            preset: Some("Voice".into()),
            device_presets: [("{0.0.1.00000000}.{guid}".to_string(), "Voice".to_string())].into_iter().collect(),
            window: None,
        };
        let mut value = serde_json::to_value(&cfg).unwrap();
        value.as_object_mut().unwrap().remove("device_presets");
        cfg.device_presets.clear();
        let parsed: AppConfig = serde_json::from_value(value).expect("old config parses");
        assert_eq!(parsed.preset.as_deref(), Some("Voice"));
        assert!(parsed.device_presets.is_empty());
    }

    #[test]
    fn set_input_remembers_and_restores_device_presets() {
        let dir = presets_dir();
        let _ = std::fs::create_dir_all(&dir);
        let write = |name: &str, chain: &ChainConfig| {
            std::fs::write(dir.join(format!("{name}.json")), serde_json::to_string(chain).unwrap()).unwrap()
        };
        let gain_chain = ChainConfig {
            slots: vec![engine::EffectSlot {
                id: 1,
                bypass: false,
                effect: engine::EffectConfig::Gain(engine::dsp::GainParams { gain_db: 6.0 }),
            }],
        };
        write("__winfx_test_a", &ChainConfig { slots: vec![] });
        write("__winfx_test_b", &gain_chain);

        let mic = |id: &str, name: &str| DeviceInfo { id: id.into(), name: name.into(), dir: Dir::Input, active: true };
        let (a, b) = (mic("{0.0.1.00000000}.{aaa}", "Test Mic A"), mic("{0.0.1.00000000}.{bbb}", "Test Mic B"));
        let mut s = AppState::load(true); // preview: no disk writes, synthetic engine

        assert!(!s.set_input(&a));
        assert!(s.load_preset("__winfx_test_a"));
        assert!(!s.set_input(&b)); // B has no dedicated preset yet
        assert!(s.load_preset("__winfx_test_b"));
        assert!(s.set_input(&a));
        assert_eq!(s.config.preset.as_deref(), Some("__winfx_test_a"));
        assert!(s.chain().slots.is_empty());
        assert!(s.set_input(&b));
        assert_eq!(s.config.preset.as_deref(), Some("__winfx_test_b"));
        assert_eq!(s.chain().slots.len(), 1);

        std::fs::remove_file(dir.join("__winfx_test_a.json")).ok();
        std::fs::remove_file(dir.join("__winfx_test_b.json")).ok();
    }
}
