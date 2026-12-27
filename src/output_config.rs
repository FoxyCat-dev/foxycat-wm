//! Output configuration planning (`SPEC-WM-001` FR-WM-004/023).
//!
//! Pure helpers resolve `[outputs."<connector>"]` TOML settings against the
//! connectors and modes reported by DRM. Kept independent from Smithay DRM
//! types so layout, mode matching, primary selection and rotation/scale
//! behavior can be unit tested without hardware.

use std::collections::BTreeMap;

use smithay::utils::{Logical, Size, Transform};

use crate::config::{OutputConfig, RotationChoice};

/// Parsed output mode string (`WxH` or `WxH@R`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeSpec {
    pub width: u32,
    pub height: u32,
    /// Optional integer refresh rate in Hz.
    pub refresh_hz: Option<u32>,
}

/// Parses a mode string (`1920x1080` or `1920x1080@60`).
pub fn parse_mode(text: &str) -> Option<ModeSpec> {
    let (size, refresh) = match text.split_once('@') {
        Some((size, refresh)) => (size, Some(refresh)),
        None => (text, None),
    };
    let (width, height) = size.split_once('x')?;
    let parse_positive = |part: &str| -> Option<u32> {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let value = part.parse::<u32>().ok()?;
        (value > 0).then_some(value)
    };
    let width = parse_positive(width)?;
    let height = parse_positive(height)?;
    let refresh_hz = match refresh {
        Some(refresh) => Some(parse_positive(refresh)?),
        None => None,
    };
    Some(ModeSpec {
        width,
        height,
        refresh_hz,
    })
}

/// Parses an output position string (`"x,y"`).
pub fn parse_position(text: &str) -> Option<(i32, i32)> {
    let (x, y) = text.split_once(',')?;
    Some((x.parse().ok()?, y.parse().ok()?))
}

/// Maps the configuration rotation enum to a Smithay output transform.
pub fn transform_for_rotation(rotation: RotationChoice) -> Transform {
    match rotation {
        RotationChoice::Normal => Transform::Normal,
        RotationChoice::Left => Transform::_90,
        RotationChoice::Right => Transform::_270,
        RotationChoice::Inverted => Transform::_180,
    }
}

/// A mode reported by a connector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeDescriptor {
    pub width: u32,
    pub height: u32,
    /// Refresh rate in millihertz (as in Smithay `output::Mode`).
    pub refresh_mhz: i32,
    pub preferred: bool,
}

/// A connected DRM connector and its available modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorDescriptor {
    pub name: String,
    pub modes: Vec<ModeDescriptor>,
}

/// Resolved configuration for an enabled output.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedOutput {
    pub connector: String,
    pub mode_index: usize,
    pub position: (i32, i32),
    pub scale: f64,
    pub rotation: RotationChoice,
    pub primary: bool,
}

/// Result of resolving output configuration.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OutputPlan {
    pub outputs: Vec<ResolvedOutput>,
    pub warnings: Vec<String>,
}

/// Resolves all connected connectors against the configured output tables.
///
/// - disabled connectors are omitted;
/// - mode strings select the closest matching connector mode, falling back to
///   the preferred mode with a warning when not available;
/// - unconfigured outputs use preferred mode, scale 1.0, normal rotation and
///   are auto-placed to the right of previously placed outputs;
/// - at most one output is primary; if none is designated the first enabled
///   output (sorted by connector name) becomes primary.
pub fn resolve_outputs(
    connectors: &[ConnectorDescriptor],
    configs: &BTreeMap<String, OutputConfig>,
) -> OutputPlan {
    let mut plan = OutputPlan::default();

    // Unknown connector entries are ignored with a warning.
    for name in configs.keys() {
        if !connectors.iter().any(|connector| &connector.name == name) {
            plan.warnings
                .push(format!("outputs.{name}: connector not present (ignored)"));
        }
    }

    let mut sorted: Vec<&ConnectorDescriptor> = connectors.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));

    let mut cursor_x = 0i32;
    let mut enabled: Vec<ResolvedOutput> = Vec::new();
    for connector in sorted {
        let config = configs.get(&connector.name);
        if config.and_then(|c| c.enabled) == Some(false) {
            continue;
        }
        if connector.modes.is_empty() {
            plan.warnings.push(format!(
                "outputs.{}: connector has no available modes (ignored)",
                connector.name
            ));
            continue;
        }
        let (mode_index, mode_warning) = select_mode(&connector.name, &connector.modes, config);
        if let Some(warning) = mode_warning {
            plan.warnings.push(warning);
        }
        let mode = &connector.modes[mode_index];
        let rotation = config
            .and_then(|c| c.rotation)
            .unwrap_or(RotationChoice::Normal);
        let scale = config
            .and_then(|c| c.scale)
            .filter(|scale| scale.is_finite() && *scale > 0.0)
            .unwrap_or(1.0);
        let transform = transform_for_rotation(rotation);
        let transformed: Size<i32, Logical> =
            transform.transform_size(Size::from((mode.width as i32, mode.height as i32)));
        let logical_w = ((f64::from(transformed.w) / scale).ceil() as i32).max(1);
        let logical_h = ((f64::from(transformed.h) / scale).ceil() as i32).max(1);

        let explicit_position = config
            .and_then(|c| c.position.as_deref())
            .and_then(parse_position);
        let position = explicit_position.unwrap_or((cursor_x, 0));
        cursor_x = cursor_x.max(position.0.saturating_add(logical_w));
        let _ = logical_h;

        enabled.push(ResolvedOutput {
            connector: connector.name.clone(),
            mode_index,
            position,
            scale,
            rotation,
            primary: false,
        });
    }

    let designated_primary = enabled.iter().position(|output| {
        configs
            .get(&output.connector)
            .and_then(|config| config.primary)
            == Some(true)
    });
    let primary_index = designated_primary.or_else(|| (!enabled.is_empty()).then_some(0));
    if let Some(index) = primary_index {
        enabled[index].primary = true;
    }

    plan.outputs = enabled;
    plan
}

fn select_mode(
    connector: &str,
    modes: &[ModeDescriptor],
    config: Option<&OutputConfig>,
) -> (usize, Option<String>) {
    let preferred = modes.iter().position(|mode| mode.preferred).unwrap_or(0);
    let Some(mode_text) = config.and_then(|c| c.mode.as_deref()) else {
        return (preferred, None);
    };
    let Some(spec) = parse_mode(mode_text) else {
        return (
            preferred,
            Some(format!(
                "outputs.{connector}.mode: invalid mode \"{mode_text}\" (using preferred mode)"
            )),
        );
    };
    let same_size: Vec<(usize, &ModeDescriptor)> = modes
        .iter()
        .enumerate()
        .filter(|(_, mode)| mode.width == spec.width && mode.height == spec.height)
        .collect();
    if same_size.is_empty() {
        return (
            preferred,
            Some(format!(
                "outputs.{connector}.mode: mode \"{mode_text}\" not available (using preferred mode)"
            )),
        );
    }
    if let Some(refresh_hz) = spec.refresh_hz {
        let target_mhz = refresh_hz as i64 * 1000;
        let best = same_size
            .into_iter()
            .min_by_key(|(_, mode)| (i64::from(mode.refresh_mhz) - target_mhz).abs())
            .map(|(index, _)| index)
            .unwrap_or(preferred);
        (best, None)
    } else {
        let chosen = same_size
            .iter()
            .find(|(_, mode)| mode.preferred)
            .or_else(|| same_size.first())
            .map(|(index, _)| *index)
            .unwrap_or(preferred);
        (chosen, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OutputConfig;

    fn connector(name: &str, modes: &[(u32, u32, i32, bool)]) -> ConnectorDescriptor {
        ConnectorDescriptor {
            name: name.to_owned(),
            modes: modes
                .iter()
                .map(|&(width, height, refresh_mhz, preferred)| ModeDescriptor {
                    width,
                    height,
                    refresh_mhz,
                    preferred,
                })
                .collect(),
        }
    }

    #[test]
    fn parses_modes_and_positions() {
        assert_eq!(
            parse_mode("1920x1080@60"),
            Some(ModeSpec {
                width: 1920,
                height: 1080,
                refresh_hz: Some(60)
            })
        );
        assert_eq!(
            parse_mode("800x600"),
            Some(ModeSpec {
                width: 800,
                height: 600,
                refresh_hz: None
            })
        );
        for invalid in [
            "",
            "800",
            "800x",
            "x600",
            "0x600",
            "800x0",
            "800x600@",
            "800x600@0",
            "800x600@60@60",
            "-1x10",
            "800X600",
        ] {
            assert!(parse_mode(invalid).is_none(), "{invalid:?}");
        }
        assert_eq!(parse_position("0,0"), Some((0, 0)));
        assert_eq!(parse_position("-1920,120"), Some((-1920, 120)));
        for invalid in ["", "0", "0,", ",0", "a,b", "1,2,3"] {
            assert!(parse_position(invalid).is_none(), "{invalid:?}");
        }
    }

    #[test]
    fn rotation_maps_to_output_transforms() {
        assert_eq!(
            transform_for_rotation(RotationChoice::Normal),
            Transform::Normal
        );
        assert_eq!(transform_for_rotation(RotationChoice::Left), Transform::_90);
        assert_eq!(
            transform_for_rotation(RotationChoice::Right),
            Transform::_270
        );
        assert_eq!(
            transform_for_rotation(RotationChoice::Inverted),
            Transform::_180
        );
    }

    #[test]
    fn resolves_defaults_preferred_mode_auto_position_and_primary() {
        let connectors = vec![
            connector(
                "DP-1",
                &[(1920, 1080, 60_000, false), (2560, 1440, 60_000, true)],
            ),
            connector("HDMI-A-1", &[(1920, 1080, 60_000, true)]),
        ];
        let plan = resolve_outputs(&connectors, &BTreeMap::new());
        assert!(plan.warnings.is_empty());
        assert_eq!(plan.outputs.len(), 2);
        // Sorted by connector name: DP-1 first (primary, preferred mode index 1), HDMI-A-1 at x=2560.
        assert_eq!(plan.outputs[0].connector, "DP-1");
        assert_eq!(plan.outputs[0].mode_index, 1);
        assert_eq!(plan.outputs[0].position, (0, 0));
        assert!(plan.outputs[0].primary);
        assert_eq!(plan.outputs[0].scale, 1.0);
        assert_eq!(plan.outputs[0].rotation, RotationChoice::Normal);
        assert_eq!(plan.outputs[1].connector, "HDMI-A-1");
        assert_eq!(plan.outputs[1].position, (2560, 0));
        assert!(!plan.outputs[1].primary);
    }

    #[test]
    fn applies_mode_position_scale_rotation_and_primary_settings() {
        let connectors = vec![
            connector("DP-1", &[(1920, 1080, 60_000, true)]),
            connector(
                "DP-2",
                &[(2560, 1440, 59_940, false), (2560, 1440, 120_000, false)],
            ),
        ];
        let mut configs = BTreeMap::new();
        configs.insert(
            "DP-1".to_owned(),
            OutputConfig {
                enabled: Some(true),
                mode: Some("1920x1080@60".to_owned()),
                position: Some("1280,0".to_owned()),
                scale: Some(1.0),
                rotation: Some(RotationChoice::Normal),
                primary: None,
            },
        );
        configs.insert(
            "DP-2".to_owned(),
            OutputConfig {
                enabled: Some(true),
                mode: Some("2560x1440@60".to_owned()),
                position: None,
                scale: Some(2.0),
                rotation: Some(RotationChoice::Left),
                primary: Some(true),
            },
        );
        let plan = resolve_outputs(&connectors, &configs);
        assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
        let dp1 = &plan.outputs[0];
        assert_eq!(dp1.position, (1280, 0));
        assert!(!dp1.primary);
        let dp2 = &plan.outputs[1];
        // Closest refresh to 60 Hz among 59.94 and 120.
        assert_eq!(dp2.mode_index, 0);
        assert_eq!(dp2.scale, 2.0);
        assert_eq!(dp2.rotation, RotationChoice::Left);
        // Auto position after DP-1's right edge (1280 + 1920) and rotated/scale
        // logical size for left rotation: height 1440 / scale 2 = 720 wide.
        assert_eq!(dp2.position, (3200, 0));
        assert!(dp2.primary, "designated primary overrides first output");
    }

    #[test]
    fn disabled_outputs_are_skipped_and_primary_falls_back() {
        let connectors = vec![
            connector("DP-1", &[(1920, 1080, 60_000, true)]),
            connector("DP-2", &[(1280, 720, 60_000, true)]),
        ];
        let mut configs = BTreeMap::new();
        configs.insert(
            "DP-1".to_owned(),
            OutputConfig {
                enabled: Some(false),
                primary: Some(true),
                ..Default::default()
            },
        );
        let plan = resolve_outputs(&connectors, &configs);
        assert_eq!(plan.outputs.len(), 1);
        assert_eq!(plan.outputs[0].connector, "DP-2");
        assert_eq!(plan.outputs[0].position, (0, 0));
        assert!(plan.outputs[0].primary);
    }

    #[test]
    fn unavailable_mode_and_unknown_connectors_warn_and_fallback() {
        let connectors = vec![connector("DP-1", &[(1920, 1080, 60_000, true)])];
        let mut configs = BTreeMap::new();
        configs.insert(
            "DP-1".to_owned(),
            OutputConfig {
                mode: Some("3840x2160@60".to_owned()),
                ..Default::default()
            },
        );
        configs.insert(
            "DP-99".to_owned(),
            OutputConfig {
                primary: Some(true),
                ..Default::default()
            },
        );
        let plan = resolve_outputs(&connectors, &configs);
        assert_eq!(plan.outputs.len(), 1);
        assert_eq!(plan.outputs[0].mode_index, 0);
        assert!(plan.outputs[0].primary);
        assert_eq!(plan.warnings.len(), 2);
        assert!(plan.warnings.iter().any(|w| w.contains("DP-99")));
        assert!(plan.warnings.iter().any(|w| w.contains("not available")));
    }

    #[test]
    fn output_without_modes_is_ignored_with_warning() {
        let connectors = vec![connector("DP-1", &[])];
        let plan = resolve_outputs(&connectors, &BTreeMap::new());
        assert!(plan.outputs.is_empty());
        assert_eq!(plan.warnings.len(), 1);
    }
}
