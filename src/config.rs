use config::{Config, ConfigError, File};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::service_state::Mode;

struct MiriDefaults;

impl MiriDefaults {
    const DEFAULT_WORKSPACE_MODE: Mode = Mode::Master;
    const MODE_CYCLE: &[Mode] = &[Mode::Scroll, Mode::Master, Mode::Grid];
    const MASTER_WIDTH_PERCENTAGE: f64 = 50.0;
    const MASTER_MAXIMIZE_SINGLE_WINDOW: bool = true;
    const SCROLL_MAINTAIN_FOCUS_ON_NEW_WINDOW: bool = false;
    const SCROLL_SPREAD_WINDOWS_ON_ENTER: bool = false;
    const SCROLL_COLUMN_WIDTH_PERCENTAGE: f64 = 50.0;
    const GRID_MAX_ROWS: usize = 2;
    const GRID_MAX_COLUMNS: usize = 3;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalConfig {
    #[serde(deserialize_with = "deserialize_mode")]
    pub default_workspace_mode: Mode,
    /// Modes cycle-focused-workspace-mode steps through, in order
    #[serde(deserialize_with = "deserialize_mode_cycle")]
    pub mode_cycle: Vec<Mode>,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            default_workspace_mode: MiriDefaults::DEFAULT_WORKSPACE_MODE,
            mode_cycle: MiriDefaults::MODE_CYCLE.to_vec(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MasterConfig {
    pub column_width_percentage: f64,
    pub maximize_single_window: bool,
}

impl Default for MasterConfig {
    fn default() -> Self {
        Self {
            column_width_percentage: MiriDefaults::MASTER_WIDTH_PERCENTAGE,
            maximize_single_window: MiriDefaults::MASTER_MAXIMIZE_SINGLE_WINDOW,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScrollConfig {
    pub maintain_focus_on_new_window: bool,
    pub spread_windows_on_enter: bool,
    pub column_width_percentage: f64,
}

impl Default for ScrollConfig {
    fn default() -> Self {
        Self {
            maintain_focus_on_new_window: MiriDefaults::SCROLL_MAINTAIN_FOCUS_ON_NEW_WINDOW,
            spread_windows_on_enter: MiriDefaults::SCROLL_SPREAD_WINDOWS_ON_ENTER,
            column_width_percentage: MiriDefaults::SCROLL_COLUMN_WIDTH_PERCENTAGE,
        }
    }
}

/// Order in which the grid fills up, see layout/grid.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GridFill {
    /// a column fills up to max_rows before the next column starts
    Rows,
    /// one row across max_columns columns, then the next row: the second window opens beside the first
    #[default]
    Columns,
    /// like "columns", but every second row runs back right to left
    Snake,
}

/// Which side of the screen the grid starts on
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GridDirection {
    /// the first window is on the left, further columns are added to the right
    #[default]
    LeftToRight,
    /// the first window is on the right, further columns are added to the left
    RightToLeft,
}

/// Where a window that joins the grid goes in fill order
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GridNewWindow {
    /// the next free slot
    #[default]
    Last,
    /// the first slot; every other window moves one slot on
    First,
    /// right after the window that was focused before it opened
    AfterFocused,
}

/// What happens to a window when the grid it ends up on already holds max_rows * max_columns windows
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GridWhenFull {
    /// the grid grows by columns that scroll off screen
    #[default]
    AddColumn,
    /// the grid grows by a further row: windows get shorter, but all of them stay on screen
    AddRow,
    /// the window moves to the next workspace on the same output that has room, and focus follows it
    NextWorkspace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GridConfig {
    pub max_rows: usize,
    pub max_columns: usize,
    pub fill: GridFill,
    pub direction: GridDirection,
    pub new_window: GridNewWindow,
    /// what happens to a newly opened window on a full grid
    pub when_full: GridWhenFull,
    /// what happens to a window moved onto a full grid; defaults to growing the grid like
    /// `when_full = "add-column"`, so manual moves do not spring away unless asked to
    pub when_full_on_move: GridWhenFull,
    /// per-output overrides, keyed by output name or EDID description (e.g. "eDP-1" or "Acer Technologies XB323U TKWEE0018521")
    pub outputs: HashMap<String, GridOutputConfig>,
    /// ordered per-output rules matching by EDID description, port name, logical resolution, or physical diagonal
    pub output_rules: Vec<GridOutputRule>,
}

impl Default for GridConfig {
    fn default() -> Self {
        Self {
            max_rows: MiriDefaults::GRID_MAX_ROWS,
            max_columns: MiriDefaults::GRID_MAX_COLUMNS,
            fill: GridFill::default(),
            direction: GridDirection::default(),
            new_window: GridNewWindow::default(),
            when_full: GridWhenFull::default(),
            when_full_on_move: GridWhenFull::AddColumn,
            outputs: HashMap::new(),
            output_rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GridOutputConfig {
    pub max_rows: Option<usize>,
    pub max_columns: Option<usize>,
    pub fill: Option<GridFill>,
    pub direction: Option<GridDirection>,
    pub new_window: Option<GridNewWindow>,
    pub when_full: Option<GridWhenFull>,
    pub when_full_on_move: Option<GridWhenFull>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GridOutputRule {
    /// Connector name (e.g. "eDP-1"), full EDID description ("Acer Technologies XB323U TKWEE0018521"),
    /// or make + model ("Lenovo Group Limited 0x403A"), matched case-insensitively.
    pub output: Option<String>,
    /// Logical width bounds in pixels.
    pub min_width: Option<u32>,
    pub max_width: Option<u32>,
    /// Logical height bounds in pixels.
    pub min_height: Option<u32>,
    pub max_height: Option<u32>,
    /// Physical screen diagonal bounds in inches (from EDID physical_size).
    pub min_diagonal: Option<f64>,
    pub max_diagonal: Option<f64>,
    pub max_rows: Option<usize>,
    pub max_columns: Option<usize>,
    pub fill: Option<GridFill>,
    pub direction: Option<GridDirection>,
    pub new_window: Option<GridNewWindow>,
    pub when_full: Option<GridWhenFull>,
    pub when_full_on_move: Option<GridWhenFull>,
}

impl GridOutputRule {
    pub fn as_output_config(&self) -> GridOutputConfig {
        GridOutputConfig {
            max_rows: self.max_rows,
            max_columns: self.max_columns,
            fill: self.fill,
            direction: self.direction,
            new_window: self.new_window,
            when_full: self.when_full,
            when_full_on_move: self.when_full_on_move,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MiriConfig {
    pub global: GlobalConfig,
    pub master: MasterConfig,
    pub scroll: ScrollConfig,
    pub grid: GridConfig,
}

impl MiriConfig {
    pub fn load() -> Self {
        match Self::try_load() {
            Ok(config) => config,
            Err(e) => {
                let config_path = Self::default_config_path();
                eprintln!("Warning: failed to load {}: {}", config_path.display(), e);
                eprintln!("Falling back to default configuration.");
                Self::default()
            }
        }
    }

    pub fn try_load() -> Result<Self, ConfigError> {
        Self::from_file(Self::default_config_path())
    }

    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Self::default());
        }
        let config = Config::builder().add_source(File::from(path.to_path_buf())).build()?;
        config.try_deserialize()
    }

    pub fn default_config_path() -> PathBuf {
        match std::env::var("HOME") {
            Ok(home) => PathBuf::from(home).join(".config").join("miri").join("config.toml"),
            Err(_) => PathBuf::from(".config/miri/config.toml"),
        }
    }
}

fn deserialize_mode<'deserialize, D>(deserializer: D) -> Result<Mode, D::Error>
where
    D: Deserializer<'deserialize>,
{
    Ok(Option::<String>::deserialize(deserializer)?
        .and_then(|name| parse_mode(&name))
        .unwrap_or(MiriDefaults::DEFAULT_WORKSPACE_MODE))
}

fn deserialize_mode_cycle<'deserialize, D>(deserializer: D) -> Result<Vec<Mode>, D::Error>
where
    D: Deserializer<'deserialize>,
{
    let mut cycle: Vec<Mode> = Vec::new();
    for name in Vec::<String>::deserialize(deserializer)? {
        match parse_mode(&name) {
            Some(mode) if !cycle.contains(&mode) => cycle.push(mode),
            Some(_) => {}
            None => eprintln!("Warning: ignoring unknown mode {:?} in global.mode_cycle", name),
        }
    }
    if cycle.is_empty() {
        cycle = MiriDefaults::MODE_CYCLE.to_vec();
    }
    Ok(cycle)
}

fn parse_mode(name: &str) -> Option<Mode> {
    match name.to_lowercase().as_str() {
        "scroll" => Some(Mode::Scroll),
        "master" => Some(Mode::Master),
        "grid" => Some(Mode::Grid),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn load_toml(test_name: &str, contents: &str) -> MiriConfig {
        let path = std::env::temp_dir().join(format!("miri-{}-{}.toml", test_name, std::process::id()));
        std::fs::write(&path, contents).unwrap();
        let config = MiriConfig::from_file(&path);
        std::fs::remove_file(&path).unwrap();
        config.expect("config parses")
    }

    #[test]
    fn mode_cycle_loads_from_toml() {
        let config = load_toml(
            "mode-cycle",
            "[global]\nmode_cycle = [\"Master\", \"bogus\", \"scroll\", \"master\"]\n",
        );
        assert_eq!(config.global.mode_cycle, vec![Mode::Master, Mode::Scroll]);
    }

    #[test]
    fn mode_cycle_defaults_to_every_mode() {
        let config = load_toml("mode-cycle-default", "[global]\nmode_cycle = []\n");
        assert_eq!(config.global.mode_cycle, MiriDefaults::MODE_CYCLE.to_vec());
        assert_eq!(
            MiriConfig::default().global.mode_cycle,
            MiriDefaults::MODE_CYCLE.to_vec()
        );
    }

    #[test]
    fn grid_settings_and_output_overrides_load_from_toml() {
        let config = load_toml(
            "grid",
            r#"
[global]
default_workspace_mode = "grid"

[grid]
max_rows = 3
fill = "rows"
direction = "right-to-left"
new_window = "after-focused"
when_full_on_move = "next-workspace"

[grid.outputs.eDP-1]
max_columns = 2
when_full = "next-workspace"
"#,
        );

        assert_eq!(config.global.default_workspace_mode, Mode::Grid);
        assert_eq!(config.grid.max_rows, 3);
        assert_eq!(config.grid.max_columns, MiriDefaults::GRID_MAX_COLUMNS);
        assert_eq!(config.grid.fill, GridFill::Rows);
        assert_eq!(config.grid.direction, GridDirection::RightToLeft);
        assert_eq!(config.grid.new_window, GridNewWindow::AfterFocused);
        assert_eq!(config.grid.when_full, GridWhenFull::AddColumn);
        assert_eq!(config.grid.when_full_on_move, GridWhenFull::NextWorkspace);
        let (name, output) = config.grid.outputs.iter().next().expect("one output override");
        assert!(name.eq_ignore_ascii_case("eDP-1"), "output name was {:?}", name);
        assert_eq!(output.max_columns, Some(2));
        assert_eq!(output.max_rows, None);
        assert_eq!(output.when_full, Some(GridWhenFull::NextWorkspace));
        assert_eq!(output.when_full_on_move, None);
    }

    #[test]
    fn add_row_loads_as_a_when_full_value() {
        let config = load_toml(
            "add-row",
            "[grid]\nwhen_full = \"add-row\"\nwhen_full_on_move = \"add-row\"\n",
        );
        assert_eq!(config.grid.when_full, GridWhenFull::AddRow);
        assert_eq!(config.grid.when_full_on_move, GridWhenFull::AddRow);
    }

    fn temp_config_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("miri-config-test-{}-{}.toml", name, std::process::id()))
    }

    #[test]
    fn from_file_rejects_invalid_toml() {
        let path = temp_config_path("invalid");
        fs::write(&path, "[global]\ndefault_workspace_mode = [\n").unwrap();
        let result = MiriConfig::from_file(&path);
        let _ = fs::remove_file(&path);
        assert!(result.is_err());
    }

    #[test]
    fn from_file_parses_valid_config() {
        let path = temp_config_path("valid");
        fs::write(
            &path,
            "[global]\ndefault_workspace_mode = \"scroll\"\n\n[master]\ncolumn_width_percentage = 60.0\n",
        )
        .unwrap();
        let result = MiriConfig::from_file(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert!(matches!(result.global.default_workspace_mode, Mode::Scroll));
        assert_eq!(result.master.column_width_percentage, 60.0);
    }

    #[test]
    fn grid_fills_row_wise_by_default() {
        // the second window opens beside the first, not below it
        assert_eq!(GridConfig::default().fill, GridFill::Columns);
    }

    #[test]
    fn snake_fill_loads_from_toml() {
        let path = std::env::temp_dir().join(format!("miri-config-snake-{}.toml", std::process::id()));
        std::fs::write(&path, "[grid]\nfill = \"snake\"\n").unwrap();
        let config = MiriConfig::from_file(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(config.expect("config parses").grid.fill, GridFill::Snake);
    }

    #[test]
    fn output_rules_load_from_toml_including_dots_and_size_bounds() {
        let config = load_toml(
            "output-rules",
            r#"
[[grid.output_rules]]
output = "Dell Inc. U2720Q ABC123"
max_columns = 3
fill = "snake"

[[grid.output_rules]]
max_width = 1920
max_diagonal = 16.0
max_columns = 2
when_full_on_move = "add-row"
"#,
        );
        assert_eq!(config.grid.output_rules.len(), 2);
        assert_eq!(
            config.grid.output_rules[0].output.as_deref(),
            Some("Dell Inc. U2720Q ABC123")
        );
        assert_eq!(config.grid.output_rules[0].max_columns, Some(3));
        assert_eq!(config.grid.output_rules[0].fill, Some(GridFill::Snake));
        assert_eq!(config.grid.output_rules[1].output, None);
        assert_eq!(config.grid.output_rules[1].max_width, Some(1920));
        assert_eq!(config.grid.output_rules[1].max_diagonal, Some(16.0));
        assert_eq!(config.grid.output_rules[1].max_columns, Some(2));
        assert_eq!(
            config.grid.output_rules[1].when_full_on_move,
            Some(GridWhenFull::AddRow)
        );
    }
}
