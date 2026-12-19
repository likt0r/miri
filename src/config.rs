use config::{Config, ConfigError, File};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::service_state::Mode;

struct MiriDefaults;

impl MiriDefaults {
    const DEFAULT_WORKSPACE_MODE: Mode = Mode::Master;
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
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            default_workspace_mode: MiriDefaults::DEFAULT_WORKSPACE_MODE,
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

/// What happens to a newly opened window when the grid already holds max_rows * max_columns windows
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GridWhenFull {
    /// the grid grows by columns that scroll off screen
    #[default]
    AddColumn,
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
    pub when_full: GridWhenFull,
    /// per-output overrides, keyed by output name (e.g. "eDP-1")
    pub outputs: HashMap<String, GridOutputConfig>,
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
            outputs: HashMap::new(),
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MiriConfig {
    pub global: GlobalConfig,
    pub master: MasterConfig,
    pub scroll: ScrollConfig,
    pub grid: GridConfig,
}

impl Default for MiriConfig {
    fn default() -> Self {
        Self {
            global: GlobalConfig::default(),
            master: MasterConfig::default(),
            scroll: ScrollConfig::default(),
            grid: GridConfig::default(),
        }
    }
}

impl MiriConfig {
    pub fn load() -> Self {
        let config_path = Self::default_config_path();
        match Self::from_file(&config_path) {
            Ok(config) => config,
            Err(e) => {
                eprintln!("Warning: failed to load {}: {}", config_path.display(), e);
                eprintln!("Falling back to default configuration.");
                Self::default()
            }
        }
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
    match Option::<String>::deserialize(deserializer)? {
        Some(s) => match s.to_lowercase().as_str() {
            "scroll" => Ok(Mode::Scroll),
            "master" => Ok(Mode::Master),
            "grid" => Ok(Mode::Grid),
            _ => Ok(MiriDefaults::DEFAULT_WORKSPACE_MODE),
        },
        None => Ok(MiriDefaults::DEFAULT_WORKSPACE_MODE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_settings_and_output_overrides_load_from_toml() {
        let path = std::env::temp_dir().join(format!("miri-config-test-{}.toml", std::process::id()));
        std::fs::write(
            &path,
            r#"
[global]
default_workspace_mode = "grid"

[grid]
max_rows = 3
fill = "rows"
direction = "right-to-left"
new_window = "after-focused"

[grid.outputs.eDP-1]
max_columns = 2
when_full = "next-workspace"
"#,
        )
        .unwrap();
        let config = MiriConfig::from_file(&path);
        std::fs::remove_file(&path).unwrap();
        let config = config.expect("config parses");

        assert_eq!(config.global.default_workspace_mode, Mode::Grid);
        assert_eq!(config.grid.max_rows, 3);
        assert_eq!(config.grid.max_columns, MiriDefaults::GRID_MAX_COLUMNS);
        assert_eq!(config.grid.fill, GridFill::Rows);
        assert_eq!(config.grid.direction, GridDirection::RightToLeft);
        assert_eq!(config.grid.new_window, GridNewWindow::AfterFocused);
        assert_eq!(config.grid.when_full, GridWhenFull::AddColumn);
        let (name, output) = config.grid.outputs.iter().next().expect("one output override");
        assert!(name.eq_ignore_ascii_case("eDP-1"), "output name was {:?}", name);
        assert_eq!(output.max_columns, Some(2));
        assert_eq!(output.max_rows, None);
        assert_eq!(output.when_full, Some(GridWhenFull::NextWorkspace));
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
}
