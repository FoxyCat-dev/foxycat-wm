//! `wm.toml` schema, defaults, and validation (`SPEC-WM-001` FR-WM-005/020/023).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use foxycat_config::{Component, ConfigSchema, Constraint};
use serde::{Deserialize, Serialize};

/// Known keybinding actions from SPEC-WM-001 FR-WM-020.
pub const KNOWN_ACTIONS: [&str; 20] = [
    "spawn_terminal",
    "spawn_files",
    "toggle_launcher",
    "lock_session",
    "cycle_next_window",
    "cycle_prev_window",
    "close_window",
    "workspace_next",
    "workspace_prev",
    "move_window_to_next_workspace",
    "move_window_to_prev_workspace",
    "snap_left",
    "snap_right",
    "toggle_maximize",
    "restore_or_minimize",
    "volume_down",
    "volume_up",
    "volume_mute",
    "brightness_down",
    "brightness_up",
];

/// Default keybindings (FR-WM-020).
pub const DEFAULT_KEYBINDINGS: [(&str, &str); 20] = [
    ("spawn_terminal", "Super+Return"),
    ("spawn_files", "Super+E"),
    ("toggle_launcher", "Super+Space"),
    ("lock_session", "Super+L"),
    ("cycle_next_window", "Alt+Tab"),
    ("cycle_prev_window", "Alt+Shift+Tab"),
    ("close_window", "Alt+F4"),
    ("workspace_next", "Super+Page_Down"),
    ("workspace_prev", "Super+Page_Up"),
    ("move_window_to_next_workspace", "Super+Shift+Page_Down"),
    ("move_window_to_prev_workspace", "Super+Shift+Page_Up"),
    ("snap_left", "Super+Left"),
    ("snap_right", "Super+Right"),
    ("toggle_maximize", "Super+Up"),
    ("restore_or_minimize", "Super+Down"),
    ("volume_down", "XF86AudioLowerVolume"),
    ("volume_up", "XF86AudioRaiseVolume"),
    ("volume_mute", "XF86AudioMute"),
    ("brightness_down", "XF86MonBrightnessDown"),
    ("brightness_up", "XF86MonBrightnessUp"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RendererChoice {
    #[default]
    Auto,
    Gl,
    Pixman,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RotationChoice {
    Normal,
    Left,
    Right,
    Inverted,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardConfig {
    pub layout: Option<String>,
    pub variant: Option<String>,
    pub options: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    pub keyboard: KeyboardConfig,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    pub enabled: Option<bool>,
    pub mode: Option<String>,
    pub position: Option<String>,
    pub scale: Option<f64>,
    pub rotation: Option<RotationChoice>,
    pub primary: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WmConfig {
    pub renderer: RendererChoice,
    pub input: InputConfig,
    pub outputs: BTreeMap<String, OutputConfig>,
    pub keybindings: BTreeMap<String, String>,
}

impl Default for WmConfig {
    fn default() -> Self {
        Self {
            renderer: RendererChoice::Auto,
            input: InputConfig::default(),
            outputs: BTreeMap::new(),
            keybindings: DEFAULT_KEYBINDINGS
                .iter()
                .map(|(action, chord)| ((*action).to_owned(), (*chord).to_owned()))
                .collect(),
        }
    }
}

/// Effective keyboard settings resolved from config and `XKB_DEFAULT_*` env.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedKeyboard {
    pub layout: String,
    pub variant: String,
    pub options: Option<String>,
}

impl WmConfig {
    /// Resolves keyboard layout/variant/options: config values override the
    /// `XKB_DEFAULT_*` environment, then built-in defaults (`us`/empty/none).
    pub fn resolved_keyboard(&self) -> ResolvedKeyboard {
        let keyboard = &self.input.keyboard;
        let layout = non_empty(keyboard.layout.as_deref())
            .or_else(|| env_non_empty("XKB_DEFAULT_LAYOUT"))
            .unwrap_or_else(|| "us".to_owned());
        let variant = non_empty(keyboard.variant.as_deref())
            .or_else(|| env_non_empty("XKB_DEFAULT_VARIANT"))
            .unwrap_or_default();
        let options =
            non_empty(keyboard.options.as_deref()).or_else(|| env_non_empty("XKB_DEFAULT_OPTIONS"));
        ResolvedKeyboard {
            layout,
            variant,
            options,
        }
    }
}

impl ConfigSchema for WmConfig {
    const COMPONENT: Component = Component::Wm;

    fn validate(&self) -> Vec<Constraint> {
        let mut issues = Vec::new();

        // Outputs
        let mut primaries = Vec::new();
        for (name, output) in &self.outputs {
            let base = format!("outputs.{name}");
            if let Some(scale) = output.scale
                && (!scale.is_finite() || scale <= 0.0)
            {
                issues.push(Constraint::error(
                    format!("{base}.scale"),
                    "scale must be a positive finite number",
                ));
            }
            if let Some(position) = &output.position
                && parse_position(position).is_none()
            {
                issues.push(Constraint::error(
                    format!("{base}.position"),
                    "position must be \"x,y\" integers",
                ));
            }
            if let Some(mode) = &output.mode
                && !valid_mode(mode)
            {
                issues.push(Constraint::error(
                    format!("{base}.mode"),
                    "mode must be \"WxH\" or \"WxH@R\"",
                ));
            }
            if output.primary == Some(true) {
                primaries.push(name.clone());
            }
        }
        if primaries.len() > 1 {
            issues.push(Constraint::error(
                "outputs",
                format!("multiple primary outputs: {}", primaries.join(", ")),
            ));
        }

        // Keybindings
        let known: BTreeSet<&str> = KNOWN_ACTIONS.iter().copied().collect();
        let mut chords: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for (action, chord) in &self.keybindings {
            if !known.contains(action.as_str()) {
                issues.push(Constraint::warning(
                    format!("keybindings.{action}"),
                    "unknown action (ignored)",
                ));
                continue;
            }
            if chord.is_empty() {
                // Empty string disables the action.
                continue;
            }
            match parse_chord(chord) {
                Ok(parsed) => chords
                    .entry(parsed.normalized())
                    .or_default()
                    .push(action.as_str()),
                Err(error) => issues.push(Constraint::error(
                    format!("keybindings.{action}"),
                    error.to_string(),
                )),
            }
        }
        for (chord, actions) in chords {
            if actions.len() > 1 {
                issues.push(Constraint::error(
                    "keybindings",
                    format!(
                        "duplicate chord \"{chord}\" bound to: {}",
                        actions.join(", ")
                    ),
                ));
            }
        }

        issues
    }
}

/// Modifier flags of a parsed chord.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub super_key: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

/// Parsed key chord (`Modifier[+Modifier...]+Key`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    pub modifiers: Modifiers,
    pub key: String,
}

impl Chord {
    /// Canonical string used for duplicate detection (fixed modifier order).
    pub fn normalized(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.modifiers.super_key {
            parts.push("Super");
        }
        if self.modifiers.ctrl {
            parts.push("Ctrl");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        parts.push(&self.key);
        parts.join("+")
    }

    /// Returns true when `modifiers` and any raw keysym name match this chord
    /// (keysym names are matched ASCII case-insensitively because xkbcommon's
    /// raw keysym for letter keys is lowercase, e.g. `e` for `Super+E`).
    pub fn matches(&self, modifiers: Modifiers, key_names: &[String]) -> bool {
        self.modifiers == modifiers
            && key_names
                .iter()
                .any(|name| self.key.eq_ignore_ascii_case(name))
    }
}

/// Executable keybinding actions (`SPEC-WM-001` FR-WM-020).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    SpawnTerminal,
    SpawnFiles,
    ToggleLauncher,
    LockSession,
    CycleNextWindow,
    CyclePrevWindow,
    CloseWindow,
    WorkspaceNext,
    WorkspacePrev,
    MoveWindowToNextWorkspace,
    MoveWindowToPrevWorkspace,
    SnapLeft,
    SnapRight,
    ToggleMaximize,
    RestoreOrMinimize,
    VolumeDown,
    VolumeUp,
    VolumeMute,
    BrightnessDown,
    BrightnessUp,
}

impl KeyAction {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "spawn_terminal" => Self::SpawnTerminal,
            "spawn_files" => Self::SpawnFiles,
            "toggle_launcher" => Self::ToggleLauncher,
            "lock_session" => Self::LockSession,
            "cycle_next_window" => Self::CycleNextWindow,
            "cycle_prev_window" => Self::CyclePrevWindow,
            "close_window" => Self::CloseWindow,
            "workspace_next" => Self::WorkspaceNext,
            "workspace_prev" => Self::WorkspacePrev,
            "move_window_to_next_workspace" => Self::MoveWindowToNextWorkspace,
            "move_window_to_prev_workspace" => Self::MoveWindowToPrevWorkspace,
            "snap_left" => Self::SnapLeft,
            "snap_right" => Self::SnapRight,
            "toggle_maximize" => Self::ToggleMaximize,
            "restore_or_minimize" => Self::RestoreOrMinimize,
            "volume_down" => Self::VolumeDown,
            "volume_up" => Self::VolumeUp,
            "volume_mute" => Self::VolumeMute,
            "brightness_down" => Self::BrightnessDown,
            "brightness_up" => Self::BrightnessUp,
            _ => return None,
        })
    }
}

/// A validated chord bound to an executable action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledKeybinding {
    pub chord: Chord,
    pub action: KeyAction,
}

/// Planned result of a live `SIGHUP` configuration reload (`FR-WM-024`).
#[derive(Debug, Clone)]
pub struct ReloadPlan {
    /// Effective configuration after applying live sections while keeping
    /// runtime-only sections (`renderer`, `outputs.*`) at their current values.
    pub effective: WmConfig,
    /// Resolved keyboard settings from the reloaded configuration.
    pub keyboard: ResolvedKeyboard,
    pub keyboard_changed: bool,
    pub renderer_changed: bool,
    pub outputs_changed: bool,
    pub applied_keybindings: usize,
}

impl WmConfig {
    /// Plans a live reload per FR-WM-024: applies `input.keyboard` and
    /// `keybindings`, keeps `renderer` and `outputs` from `current`, and
    /// reports differences for the non-live sections.
    pub fn plan_reload(current: &Self, reloaded: &Self) -> ReloadPlan {
        let keyboard = reloaded.resolved_keyboard();
        let keyboard_changed = current.resolved_keyboard() != keyboard;
        let renderer_changed = current.renderer != reloaded.renderer;
        let outputs_changed = current.outputs != reloaded.outputs;

        let mut effective = current.clone();
        effective.input = reloaded.input.clone();
        effective.keybindings = reloaded.keybindings.clone();
        let applied_keybindings = effective.compiled_keybindings().len();

        ReloadPlan {
            effective,
            keyboard,
            keyboard_changed,
            renderer_changed,
            outputs_changed,
            applied_keybindings,
        }
    }
}

impl WmConfig {
    /// Compiles valid, enabled, known keybindings into executable chords.
    /// Invalid/unknown entries are skipped (validation reports them).
    pub fn compiled_keybindings(&self) -> Vec<CompiledKeybinding> {
        let mut compiled = Vec::new();
        for (name, chord_text) in &self.keybindings {
            let Some(action) = KeyAction::from_name(name) else {
                continue;
            };
            if chord_text.is_empty() {
                continue;
            }
            if let Ok(chord) = parse_chord(chord_text) {
                compiled.push(CompiledKeybinding { chord, action });
            }
        }
        compiled
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChordError(String);

impl fmt::Display for ChordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChordError {}

fn chord_error(message: impl Into<String>) -> ChordError {
    ChordError(message.into())
}

/// Parses a single chord string per FR-WM-020: case-insensitive modifiers from
/// `Super`, `Ctrl`, `Alt`, `Shift`; at least one of `Super`/`Ctrl`/`Alt`
/// required unless the key is a standalone `XF86*` media/function keysym; a
/// non-empty key name (xkbcommon keysym name) at the end.
pub fn parse_chord(chord: &str) -> Result<Chord, ChordError> {
    let mut parts: Vec<&str> = chord.split('+').collect();
    let key = parts.pop().expect("at least one part");
    if key.is_empty() || key.chars().any(char::is_whitespace) {
        return Err(chord_error("missing or invalid key name"));
    }
    if parts.is_empty() {
        if key
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("XF86"))
        {
            return Ok(Chord {
                modifiers: Modifiers::default(),
                key: key.to_owned(),
            });
        }
        return Err(chord_error(
            "chord must contain at least one modifier and a key",
        ));
    }

    let mut modifiers = Modifiers::default();
    for part in parts {
        if part.is_empty() {
            return Err(chord_error("empty modifier in chord"));
        }
        match part.to_ascii_lowercase().as_str() {
            "super" => set_modifier(&mut modifiers.super_key, "Super")?,
            "ctrl" => set_modifier(&mut modifiers.ctrl, "Ctrl")?,
            "alt" => set_modifier(&mut modifiers.alt, "Alt")?,
            "shift" => set_modifier(&mut modifiers.shift, "Shift")?,
            _ => return Err(chord_error(format!("unknown modifier \"{part}\""))),
        }
    }
    if !(modifiers.super_key || modifiers.ctrl || modifiers.alt) {
        return Err(chord_error(
            "chord requires at least one of Super, Ctrl, or Alt",
        ));
    }
    Ok(Chord {
        modifiers,
        key: key.to_owned(),
    })
}

fn set_modifier(flag: &mut bool, name: &str) -> Result<(), ChordError> {
    if *flag {
        return Err(chord_error(format!("duplicate modifier \"{name}\"")));
    }
    *flag = true;
    Ok(())
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.filter(|s| !s.is_empty()).map(str::to_owned)
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn valid_mode(mode: &str) -> bool {
    let (size, refresh) = match mode.split_once('@') {
        Some((size, refresh)) => (size, Some(refresh)),
        None => (mode, None),
    };
    let Some((width, height)) = size.split_once('x') else {
        return false;
    };
    let positive = |text: &str| {
        !text.is_empty()
            && text.bytes().all(|b| b.is_ascii_digit())
            && text.parse::<u32>().is_ok_and(|v| v > 0)
    };
    positive(width) && positive(height) && refresh.is_none_or(positive)
}

fn parse_position(position: &str) -> Option<(i32, i32)> {
    let (x, y) = position.split_once(',')?;
    Some((x.parse().ok()?, y.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use foxycat_config::{LoadOptions, Severity, load};

    #[test]
    fn defaults_match_spec() {
        let config = WmConfig::default();
        assert_eq!(config.renderer, RendererChoice::Auto);
        assert_eq!(config.input.keyboard, KeyboardConfig::default());
        assert!(config.outputs.is_empty());
        assert_eq!(config.keybindings.len(), KNOWN_ACTIONS.len());
        for (action, chord) in DEFAULT_KEYBINDINGS {
            assert_eq!(
                config.keybindings.get(action).map(String::as_str),
                Some(chord)
            );
        }
        assert!(config.validate().is_empty());
    }

    #[test]
    fn resolves_keyboard_explicit_and_explicit_overrides() {
        let mut config = WmConfig::default();
        config.input.keyboard = KeyboardConfig {
            layout: Some("jp".into()),
            variant: Some("kana".into()),
            options: Some("ctrl:nocaps".into()),
        };
        let resolved = config.resolved_keyboard();
        assert_eq!(resolved.layout, "jp");
        assert_eq!(resolved.variant, "kana");
        assert_eq!(resolved.options.as_deref(), Some("ctrl:nocaps"));
    }

    #[test]
    fn parses_valid_chords() {
        let chord = parse_chord("Super+Shift+Return").unwrap();
        assert!(chord.modifiers.super_key && chord.modifiers.shift);
        assert!(!chord.modifiers.ctrl && !chord.modifiers.alt);
        assert_eq!(chord.key, "Return");
        assert_eq!(chord.normalized(), "Super+Shift+Return");

        let lower = parse_chord("ctrl+alt+1").unwrap();
        assert_eq!(lower.normalized(), "Ctrl+Alt+1");
        assert_eq!(
            parse_chord("Shift+Super+Alt+Ctrl+Page_Down")
                .unwrap()
                .normalized(),
            "Super+Ctrl+Alt+Shift+Page_Down"
        );
        assert_eq!(parse_chord("Super+Space").unwrap().key, "Space");
        let media = parse_chord("XF86AudioRaiseVolume").unwrap();
        assert_eq!(media.modifiers, Modifiers::default());
        assert_eq!(media.normalized(), "XF86AudioRaiseVolume");
        assert_eq!(
            parse_chord("xf86MonBrightnessUp").unwrap().key,
            "xf86MonBrightnessUp"
        );
        assert!(parse_chord("Shift+XF86AudioMute").is_err());
    }

    #[test]
    fn rejects_invalid_chords() {
        for invalid in [
            "",
            "A",
            "Shift+A",
            "Super",
            "Super+",
            "+A",
            "Super+Ctrl+",
            "Meta+A",
            "Super+Super+A",
            "Super+ A",
            "Super+A B",
        ] {
            assert!(
                parse_chord(invalid).is_err(),
                "{invalid:?} should be rejected"
            );
        }
    }

    #[test]
    fn every_known_action_compiles_with_defaults() {
        for name in KNOWN_ACTIONS {
            assert!(
                KeyAction::from_name(name).is_some(),
                "{name} mapping missing"
            );
        }
        assert!(KeyAction::from_name("warp_drive").is_none());
        let compiled = WmConfig::default().compiled_keybindings();
        assert_eq!(compiled.len(), KNOWN_ACTIONS.len());
        let has = |action: KeyAction, expected: &str| {
            compiled
                .iter()
                .any(|binding| binding.action == action && binding.chord.normalized() == expected)
        };
        assert!(has(KeyAction::SpawnTerminal, "Super+Return"));
        assert!(has(KeyAction::ToggleLauncher, "Super+Space"));
        assert!(has(KeyAction::LockSession, "Super+L"));
        assert!(has(KeyAction::CyclePrevWindow, "Alt+Shift+Tab"));
        assert!(has(KeyAction::WorkspaceNext, "Super+Page_Down"));
        assert!(has(KeyAction::RestoreOrMinimize, "Super+Down"));
        assert!(has(KeyAction::VolumeUp, "XF86AudioRaiseVolume"));
        assert!(has(KeyAction::VolumeDown, "XF86AudioLowerVolume"));
        assert!(has(KeyAction::VolumeMute, "XF86AudioMute"));
        assert!(has(KeyAction::BrightnessUp, "XF86MonBrightnessUp"));
        assert!(has(KeyAction::BrightnessDown, "XF86MonBrightnessDown"));

        // Disabled and unknown actions are skipped when compiling.
        let mut config = WmConfig::default();
        config.keybindings.insert("spawn_files".into(), "".into());
        config
            .keybindings
            .insert("mystery".into(), "Super+M".into());
        let compiled = config.compiled_keybindings();
        assert_eq!(compiled.len(), KNOWN_ACTIONS.len() - 1);
        assert!(
            !compiled
                .iter()
                .any(|binding| binding.action == KeyAction::SpawnFiles)
        );
    }

    #[test]
    fn chord_matching_is_case_insensitive_for_keysym_names() {
        let chord = parse_chord("Super+E").unwrap();
        let mods = Modifiers {
            super_key: true,
            ..Default::default()
        };
        assert!(chord.matches(mods, &["e".to_owned()]));
        assert!(chord.matches(mods, &["E".to_owned()]));
        assert!(!chord.matches(mods, &["r".to_owned()]));
        let other_mods = Modifiers {
            super_key: true,
            shift: true,
            ..Default::default()
        };
        assert!(!chord.matches(other_mods, &["e".to_owned()]));
    }

    #[test]
    fn validation_reports_duplicate_chords_as_errors() {
        let mut config = WmConfig::default();
        config
            .keybindings
            .insert("spawn_files".into(), "Super+Return".into());
        let issues = config.validate();
        assert!(
            issues.iter().any(|issue| issue.severity == Severity::Error
                && issue.message.contains("duplicate chord"))
        );
    }

    #[test]
    fn validation_reports_unknown_actions_as_warnings_and_disabled_as_ok() {
        let mut config = WmConfig::default();
        config
            .keybindings
            .insert("launch_rocket".into(), "Super+R".into());
        config.keybindings.insert("spawn_files".into(), "".into());
        let issues = config.validate();
        let warnings: Vec<_> = issues
            .iter()
            .filter(|issue| issue.severity == Severity::Warning)
            .collect();
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0].key_path.as_deref(),
            Some("keybindings.launch_rocket")
        );
        assert!(warnings[0].message.contains("unknown action"));
        assert!(!issues.iter().any(|issue| issue.severity == Severity::Error));
    }

    #[test]
    fn validation_reports_invalid_chord_and_bad_outputs() {
        let mut config = WmConfig::default();
        config
            .keybindings
            .insert("spawn_terminal".into(), "Shift+Return".into());
        config.outputs.insert(
            "DP-1".into(),
            OutputConfig {
                scale: Some(0.0),
                position: Some("left".into()),
                mode: Some("FHD".into()),
                primary: Some(true),
                ..Default::default()
            },
        );
        config.outputs.insert(
            "HDMI-A-1".into(),
            OutputConfig {
                primary: Some(true),
                ..Default::default()
            },
        );
        let issues = config.validate();
        let errors: Vec<_> = issues
            .iter()
            .filter(|issue| issue.severity == Severity::Error)
            .collect();
        let paths: Vec<&str> = errors
            .iter()
            .filter_map(|e| e.key_path.as_deref())
            .collect();
        assert!(paths.contains(&"keybindings.spawn_terminal"), "{paths:?}");
        assert!(paths.contains(&"outputs.DP-1.scale"), "{paths:?}");
        assert!(paths.contains(&"outputs.DP-1.position"), "{paths:?}");
        assert!(paths.contains(&"outputs.DP-1.mode"), "{paths:?}");
        assert!(paths.contains(&"outputs"), "{paths:?}");
    }

    #[test]
    fn valid_output_settings_pass_validation() {
        let mut config = WmConfig::default();
        config.outputs.insert(
            "DP-1".into(),
            OutputConfig {
                enabled: Some(true),
                mode: Some("1920x1080@60".into()),
                position: Some("-1920,0".into()),
                scale: Some(1.5),
                rotation: Some(RotationChoice::Normal),
                primary: Some(true),
            },
        );
        config.outputs.insert(
            "HDMI-A-1".into(),
            OutputConfig {
                mode: Some("2560x1440".into()),
                primary: Some(false),
                ..Default::default()
            },
        );
        assert!(config.validate().is_empty());
    }

    #[test]
    fn loads_through_foxycat_config_with_overrides_warnings_and_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::create_dir_all(root.join("xdg/foxycat")).unwrap();
        std::fs::write(
            root.join("etc/wm.toml"),
            "[input.keyboard]\nlayout = \"us\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("xdg/foxycat/wm.toml"),
            "renderer = \"pixman\"\n[input.keyboard]\nlayout = \"jp\"\nvariant = \"kana\"\n[keybindings]\nspawn_terminal = \"Super+Shift+T\"\nmystery_action = \"Super+M\"\n[outputs.\"DP-1\"]\nenabled = true\nmode = \"1920x1080@60\"\nposition = \"1280,0\"\nscale = 2.0\nrotation = \"left\"\nprimary = true\n",
        )
        .unwrap();
        let options = LoadOptions::new(Component::Wm)
            .with_system_dir(root.join("etc"))
            .with_user_config_dir(root.join("xdg/foxycat"));
        let loaded = load::<WmConfig>(&options);
        assert!(!loaded.used_defaults);
        assert_eq!(loaded.config.renderer, RendererChoice::Pixman);
        assert_eq!(loaded.config.input.keyboard.layout.as_deref(), Some("jp"));
        assert_eq!(
            loaded.config.input.keyboard.variant.as_deref(),
            Some("kana")
        );
        assert_eq!(
            loaded
                .config
                .keybindings
                .get("spawn_terminal")
                .map(String::as_str),
            Some("Super+Shift+T")
        );
        let output = &loaded.config.outputs["DP-1"];
        assert_eq!(output.enabled, Some(true));
        assert_eq!(output.mode.as_deref(), Some("1920x1080@60"));
        assert_eq!(output.position.as_deref(), Some("1280,0"));
        assert_eq!(output.scale, Some(2.0));
        assert_eq!(output.rotation, Some(RotationChoice::Left));
        assert_eq!(output.primary, Some(true));
        assert_eq!(loaded.warnings().count(), 1);
        let warning = loaded.warnings().next().unwrap();
        assert_eq!(
            warning.key_path.as_deref(),
            Some("keybindings.mystery_action")
        );
        assert_eq!(loaded.errors().count(), 0);

        // Invalid chord in user config -> validation error + default fallback.
        std::fs::write(
            root.join("xdg/foxycat/wm.toml"),
            "[keybindings]\nspawn_terminal = \"Shift+Return\"\n",
        )
        .unwrap();
        let loaded = load::<WmConfig>(&options);
        assert!(loaded.used_defaults);
        assert_eq!(loaded.config, WmConfig::default());
        let error = loaded.errors().next().unwrap();
        assert_eq!(
            error.key_path.as_deref(),
            Some("keybindings.spawn_terminal")
        );
        assert_eq!(
            error.source.as_deref(),
            Some(root.join("xdg/foxycat/wm.toml").as_path())
        );
    }

    /// REQ: FR-WM-024 — valid reload applies keybindings and keyboard settings
    /// live while preserving renderer and outputs and reporting their changes.
    #[test]
    fn reload_plan_applies_live_sections_and_preserves_runtime_only() {
        let mut current = WmConfig {
            renderer: RendererChoice::Gl,
            input: InputConfig {
                keyboard: KeyboardConfig {
                    layout: Some("us".into()),
                    variant: Some("basic".into()),
                    options: None,
                },
            },
            ..Default::default()
        };
        current.outputs.insert(
            "DP-1".into(),
            OutputConfig {
                enabled: Some(true),
                mode: Some("1920x1080@60".into()),
                ..Default::default()
            },
        );

        let mut reloaded = current.clone();
        reloaded.renderer = RendererChoice::Pixman;
        reloaded.outputs.clear();
        reloaded.outputs.insert(
            "HDMI-A-1".into(),
            OutputConfig {
                enabled: Some(false),
                ..Default::default()
            },
        );
        reloaded.input.keyboard = KeyboardConfig {
            layout: Some("jp".into()),
            variant: Some("kana".into()),
            options: Some("ctrl:nocaps".into()),
        };
        reloaded
            .keybindings
            .insert("spawn_terminal".into(), "Super+Shift+T".into());

        let plan = WmConfig::plan_reload(&current, &reloaded);
        assert!(plan.keyboard_changed);
        assert!(plan.renderer_changed);
        assert!(plan.outputs_changed);
        assert_eq!(plan.keyboard.layout, "jp");
        assert_eq!(plan.keyboard.variant, "kana");
        assert_eq!(plan.effective.input.keyboard, reloaded.input.keyboard);
        assert_eq!(
            plan.effective
                .keybindings
                .get("spawn_terminal")
                .map(String::as_str),
            Some("Super+Shift+T")
        );
        assert_eq!(plan.effective.keybindings, reloaded.keybindings);
        assert_eq!(
            plan.applied_keybindings,
            reloaded.compiled_keybindings().len()
        );
        assert_eq!(plan.effective.renderer, RendererChoice::Gl);
        assert_eq!(plan.effective.outputs, current.outputs);
    }

    /// REQ: FR-WM-024 — invalid reloaded configuration falls back to built-in
    /// defaults for live settings, keeps non-live runtime values, and reports
    /// diagnostics/errors without ending the compositor.
    #[test]
    fn reload_plan_uses_built_in_defaults_for_invalid_reloaded_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wm.toml");
        std::fs::write(&path, "[keybindings]\nspawn_terminal = \"Shift+Return\"\n").unwrap();
        let options = LoadOptions::new(Component::Wm).with_config_override(&path);
        let loaded = load::<WmConfig>(&options);
        assert!(loaded.used_defaults);
        assert!(loaded.has_errors());
        assert_eq!(loaded.config, WmConfig::default());

        let default_layout = WmConfig::default().resolved_keyboard().layout;
        let current_layout = if default_layout == "us" { "jp" } else { "us" };
        let mut current = WmConfig {
            renderer: RendererChoice::Gl,
            input: InputConfig {
                keyboard: KeyboardConfig {
                    layout: Some(current_layout.into()),
                    variant: Some("basic".into()),
                    options: None,
                },
            },
            ..Default::default()
        };
        current.outputs.insert(
            "DP-1".into(),
            OutputConfig {
                primary: Some(true),
                ..Default::default()
            },
        );

        let plan = WmConfig::plan_reload(&current, &loaded.config);
        assert!(plan.keyboard_changed);
        assert!(plan.renderer_changed);
        assert!(plan.outputs_changed);
        assert_eq!(plan.effective.input.keyboard, KeyboardConfig::default());
        assert_eq!(plan.effective.keybindings, WmConfig::default().keybindings);
        assert_eq!(
            plan.applied_keybindings,
            WmConfig::default().compiled_keybindings().len()
        );
        assert_eq!(plan.effective.renderer, RendererChoice::Gl);
        assert_eq!(plan.effective.outputs, current.outputs);
    }
}
