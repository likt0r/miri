//! Grid layout: windows fill columns of at most `max_rows` windows, and at most `max_columns` columns share
//! the screen; further columns scroll like niri's normal layout, or with `when_full = "add-row"` the grid
//! grows a further row instead so every window stays on screen.
//!
//! `fill` decides the order in which the grid fills up (max_rows = 2, max_columns = 3):
//!
//! ```text
//! rows:    [1/2] [3/4] [5/6] [7/8] ...   a column fills up before the next one starts
//! columns: [1/4] [2/5] [3/6] [7/8] ...   one row across all columns, then the next row
//! snake:   [1/6] [2/5] [3/4] [7/8] ...   every row after the first runs right to left
//! ```
//!
//! `direction` mirrors the columns on screen: right-to-left puts the first window on the right and adds further
//! columns to its left. `new_window` places a window that joins the workspace: last (the next free slot), first
//! (every other window moves one slot on), or right after the window that was focused before it opened.
//!
//! The layout is rebuilt from niri's actual state after every step, so it also tidies up after windows close
//! (the remaining windows move up) or were moved around by hand. Every step is a `consume-or-expel` action on a
//! window id, which needs no focus change.

use std::time::Duration;

use niri_ipc::{Action, Request, Response, SizeChange, socket::Socket};
use serde::{Deserialize, Serialize};

use crate::config::{
    GridConfig, GridDirection, GridFill, GridNewWindow, GridOutputConfig, GridOutputRule, GridWhenFull,
};
use crate::niri_ipc_utils::{get_output, send_action};
use crate::service_state::MiriWorkspace;

use super::Arrival;

/// Columns of window ids, left to right, each top to bottom.
pub type Columns = Vec<Vec<u64>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Left,
    Right,
}

/// Identifying metadata of a niri output, used to match per-output grid rules by hardware ID
/// (make/model/serial), connector port, logical resolution, or physical diagonal.
#[derive(Debug, Clone, Default)]
pub struct OutputDescriptor {
    pub name: String,
    pub make: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    /// Logical (or fallback mode) dimensions in pixels: (width, height).
    pub logical_size: Option<(u32, u32)>,
    /// Physical dimensions in millimeters: (width_mm, height_mm).
    pub physical_size_mm: Option<(u32, u32)>,
}

impl OutputDescriptor {
    pub fn from_name(name: &str) -> Self {
        Self {
            name: name.to_string(),
            ..Default::default()
        }
    }

    pub fn from_niri_output(output: &niri_ipc::Output) -> Self {
        let make = Some(output.make.trim().to_string()).filter(|s| !s.is_empty());
        let model = Some(output.model.trim().to_string()).filter(|s| !s.is_empty());
        let serial = output
            .serial
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
            .map(str::to_string);
        let logical_size = output.logical.map(|l| (l.width, l.height)).or_else(|| {
            output
                .current_mode
                .and_then(|index| output.modes.get(index))
                .or_else(|| output.modes.iter().find(|mode| mode.is_preferred))
                .or_else(|| output.modes.first())
                .map(|mode| (u32::from(mode.width), u32::from(mode.height)))
        });
        let physical_size_mm = output.physical_size.filter(|&(w, h)| w > 0 && h > 0);
        Self {
            name: output.name.clone(),
            make,
            model,
            serial,
            logical_size,
            physical_size_mm,
        }
    }

    /// `"<make> <model>"` (without serial), when either make or model is known.
    pub fn make_model(&self) -> Option<String> {
        let parts: Vec<&str> = [self.make.as_deref(), self.model.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() { None } else { Some(parts.join(" ")) }
    }

    /// `"<make> <model> <serial>"` when a real serial is known.
    pub fn full_description(&self) -> Option<String> {
        let mm = self.make_model()?;
        let serial = self.serial.as_deref()?;
        Some(format!("{} {}", mm, serial))
    }

    /// Niri's human-readable output description (`"<make> <model> <serial|Unknown>"`), as shown in `niri msg outputs`.
    pub fn niri_description(&self) -> Option<String> {
        let mm = self.make_model()?;
        let serial = self.serial.as_deref().unwrap_or("Unknown");
        Some(format!("{} {}", mm, serial))
    }

    /// Physical screen diagonal in inches, derived from EDID physical_size (mm).
    pub fn diagonal_inches(&self) -> Option<f64> {
        self.physical_size_mm
            .map(|(w, h)| (f64::from(w)).hypot(f64::from(h)) / 25.4)
    }
}

fn normalized_eq(a: &str, b: &str) -> bool {
    let mut a_words = a.split_whitespace();
    let mut b_words = b.split_whitespace();
    loop {
        match (a_words.next(), b_words.next()) {
            (Some(aw), Some(bw)) if aw.eq_ignore_ascii_case(bw) => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn match_output_pattern(pattern: &str, desc: &OutputDescriptor) -> Option<u8> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return None;
    }
    if desc
        .full_description()
        .as_deref()
        .is_some_and(|full| normalized_eq(pattern, full))
    {
        return Some(30);
    }
    if desc
        .niri_description()
        .as_deref()
        .is_some_and(|niri_desc| normalized_eq(pattern, niri_desc))
    {
        return Some(25);
    }
    if desc
        .make_model()
        .as_deref()
        .is_some_and(|mm| normalized_eq(pattern, mm))
    {
        return Some(20);
    }
    if !desc.name.is_empty() && normalized_eq(pattern, &desc.name) {
        return Some(10);
    }
    None
}

fn rule_match_specificity(rule: &GridOutputRule, desc: &OutputDescriptor) -> Option<u8> {
    let output_pattern = rule.output.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let has_resolution =
        rule.min_width.is_some() || rule.max_width.is_some() || rule.min_height.is_some() || rule.max_height.is_some();
    let has_diagonal = rule.min_diagonal.is_some() || rule.max_diagonal.is_some();
    if output_pattern.is_none() && !has_resolution && !has_diagonal {
        return None;
    }

    let mut specificity = 0u8;
    if let Some(pattern) = output_pattern {
        specificity += match_output_pattern(pattern, desc)?;
    }
    if has_resolution {
        let (width, height) = desc.logical_size?;
        if rule.min_width.is_some_and(|min| width < min) {
            return None;
        }
        if rule.max_width.is_some_and(|max| width > max) {
            return None;
        }
        if rule.min_height.is_some_and(|min| height < min) {
            return None;
        }
        if rule.max_height.is_some_and(|max| height > max) {
            return None;
        }
        specificity += 2;
    }
    if has_diagonal {
        let diagonal = desc.diagonal_inches()?;
        // small tolerance (0.05") so nominal sizes like 14.0" match cleanly despite mm rounding
        if rule.min_diagonal.is_some_and(|min| diagonal + 0.05 < min) {
            return None;
        }
        if rule.max_diagonal.is_some_and(|max| diagonal - 0.05 > max) {
            return None;
        }
        specificity += 1;
    }
    Some(specificity)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridShape {
    pub max_rows: usize,
    pub max_columns: usize,
    pub fill: GridFill,
    pub direction: GridDirection,
    pub new_window: GridNewWindow,
    pub when_full: GridWhenFull,
    pub when_full_on_move: GridWhenFull,
}

impl GridShape {
    pub fn for_output(config: &GridConfig, output: Option<&str>) -> Self {
        let desc = output.map(OutputDescriptor::from_name);
        Self::for_output_descriptor(config, desc.as_ref())
    }

    pub fn for_live_output(config: &GridConfig, output: Option<&str>, socket: &mut Socket) -> Self {
        let Some(output_name) = output else {
            return Self::for_output_descriptor(config, None);
        };
        if config.outputs.is_empty() && config.output_rules.is_empty() {
            return Self::for_output_descriptor(config, None);
        }
        let desc = get_output(socket, output_name)
            .map(|info| OutputDescriptor::from_niri_output(&info))
            .unwrap_or_else(|| OutputDescriptor::from_name(output_name));
        Self::for_output_descriptor(config, Some(&desc))
    }

    pub fn for_output_descriptor(config: &GridConfig, output: Option<&OutputDescriptor>) -> Self {
        let matched: Option<GridOutputConfig> = output.and_then(|desc| {
            let mut best: Option<(u8, GridOutputConfig)> = None;
            for rule in &config.output_rules {
                if let Some(score) = rule_match_specificity(rule, desc)
                    && best.as_ref().is_none_or(|(best_score, _)| score > *best_score)
                {
                    best = Some((score, rule.as_output_config()));
                }
            }
            // Legacy `[grid.outputs."<key>"]` map, sorted by key for deterministic tie-breaking.
            let mut legacy: Vec<(&String, &GridOutputConfig)> = config.outputs.iter().collect();
            legacy.sort_by_key(|(a, _)| *a);
            for (name, output_config) in legacy {
                if let Some(score) = match_output_pattern(name, desc)
                    && best.as_ref().is_none_or(|(best_score, _)| score > *best_score)
                {
                    best = Some((score, output_config.clone()));
                }
            }
            best.map(|(_, cfg)| cfg)
        });
        let output_config = matched.as_ref();
        GridShape {
            max_rows: output_config.and_then(|o| o.max_rows).unwrap_or(config.max_rows).max(1),
            max_columns: output_config
                .and_then(|o| o.max_columns)
                .unwrap_or(config.max_columns)
                .max(1),
            fill: output_config.and_then(|o| o.fill).unwrap_or(config.fill),
            direction: output_config.and_then(|o| o.direction).unwrap_or(config.direction),
            new_window: output_config.and_then(|o| o.new_window).unwrap_or(config.new_window),
            when_full: output_config.and_then(|o| o.when_full).unwrap_or(config.when_full),
            when_full_on_move: output_config
                .and_then(|o| o.when_full_on_move)
                .unwrap_or(config.when_full_on_move),
        }
    }

    pub fn capacity(&self) -> usize {
        self.max_rows * self.max_columns
    }

    /// (column, row) of the window at position `index` in fill order.
    pub fn slot(&self, index: usize) -> (usize, usize) {
        match self.fill {
            GridFill::Rows => (index / self.max_rows, index % self.max_rows),
            GridFill::Columns => {
                let screen = self.max_columns * self.max_rows;
                if index < screen {
                    (index % self.max_columns, index / self.max_columns)
                } else {
                    // the screen is full: further columns scroll and fill top to bottom
                    let overflow = index - screen;
                    (self.max_columns + overflow / self.max_rows, overflow % self.max_rows)
                }
            }
            GridFill::Snake => {
                let screen = self.max_columns * self.max_rows;
                if index < screen {
                    let row = index / self.max_columns;
                    let k = index % self.max_columns;
                    // the first row runs left to right, every row after it back right to left
                    let column = if row == 0 { k } else { self.max_columns - 1 - k };
                    (column, row)
                } else {
                    let overflow = index - screen;
                    (self.max_columns + overflow / self.max_rows, overflow % self.max_rows)
                }
            }
        }
    }

    /// Sort key that orders windows by where they sit in fill order, given their (column, row).
    fn fill_order_key(&self, column: usize, row: usize) -> (usize, usize, usize) {
        match self.fill {
            GridFill::Rows => (0, column, row),
            GridFill::Columns if column < self.max_columns => (0, row, column),
            GridFill::Columns => (1, column, row),
            GridFill::Snake if column < self.max_columns => (
                0,
                row,
                if row == 0 {
                    column
                } else {
                    self.max_columns - 1 - column
                },
            ),
            GridFill::Snake => (1, column, row),
        }
    }

    /// Windows in fill order.
    pub fn fill_order(&self, columns: &Columns) -> Vec<u64> {
        let mut windows: Vec<((usize, usize, usize), u64)> = columns
            .iter()
            .enumerate()
            .flat_map(|(column, ids)| ids.iter().enumerate().map(move |(row, id)| ((column, row), *id)))
            .map(|((column, row), id)| (self.fill_order_key(column, row), id))
            .collect();
        windows.sort();
        windows.into_iter().map(|(_, id)| id).collect()
    }

    /// The columns as they would be left-to-right: reversed for right-to-left, unchanged otherwise.
    fn oriented(&self, columns: &Columns) -> Columns {
        let mut columns = columns.clone();
        if self.direction == GridDirection::RightToLeft {
            columns.reverse();
        }
        columns
    }

    pub fn target(&self, order: &[u64]) -> Columns {
        let mut target: Columns = Vec::new();
        for (index, id) in order.iter().enumerate() {
            let (column, row) = self.slot(index);
            if target.len() <= column {
                target.resize(column + 1, Vec::new());
            }
            debug_assert_eq!(target[column].len(), row, "slots must fill each column top to bottom");
            target[column].push(*id);
        }
        target
    }

    pub fn physical_target(&self, order: &[u64]) -> Columns {
        self.oriented(&self.target(order))
    }

    /// Column width in percent of the screen: the columns share it until there are more than `max_columns`.
    pub fn column_width_percentage(&self, column_count: usize) -> f64 {
        100.0 / column_count.clamp(1, self.max_columns) as f64
    }

    /// The `when_full` policy that governs a change: a window that was moved onto the workspace
    /// follows `when_full_on_move`, everything else follows `when_full`.
    pub fn when_full_for(&self, change: &GridChange) -> GridWhenFull {
        match change {
            GridChange::Gained {
                arrival: Arrival::MovedIn,
                ..
            } => self.when_full_on_move,
            _ => self.when_full,
        }
    }

    /// The shape of a workspace holding `window_count` windows under the `when_full` policy
    /// `when_full`. With [`GridWhenFull::AddRow`] the grid grows one row at a time so every window
    /// stays on screen and just gets shorter; with any other policy the configured shape is kept
    /// and windows past the screen scroll like niri's normal layout.
    pub fn grown_to_fit(&self, window_count: usize, when_full: GridWhenFull) -> Self {
        if window_count > self.capacity() && when_full == GridWhenFull::AddRow {
            let mut grown = *self;
            grown.max_rows = window_count.div_ceil(self.max_columns);
            grown
        } else {
            *self
        }
    }
}

fn find(columns: &Columns, id: u64) -> Option<(usize, usize)> {
    columns
        .iter()
        .enumerate()
        .find_map(|(column, ids)| ids.iter().position(|other| *other == id).map(|row| (column, row)))
}

/// The next `consume-or-expel` step that brings `current` closer to `target`, or None once they match.
///
/// Columns left of the first difference are final. For the first wrong slot (column i, row r):
/// - windows below row r in column i are expelled to the right, bottom first,
/// - any extra windows left below `wanted.len()` in column i are expelled to the right before moving
///   on to column i + 1, so later columns never drag a window leftward across finalized columns,
/// - when column i holds a lone stray window `x` and column i + 1 already matches `wanted`'s prefix
///   with `x` at the bottom, consuming `x` right completes column i in one move without disturbing
///   column i + 1,
/// - otherwise the window that belongs in the slot moves left: alone in a column it joins the column
///   to its left (at the bottom), sharing a column it is expelled into a new column to the left.
pub fn next_step(current: &Columns, target: &Columns) -> Option<(u64, Direction)> {
    for (column, wanted) in target.iter().enumerate() {
        for (row, id) in wanted.iter().enumerate() {
            let here = current.get(column);
            if here.and_then(|ids| ids.get(row)) == Some(id) {
                continue;
            }

            if row > 0
                && let Some(here) = here
                && here.len() > row
            {
                return Some((here[here.len() - 1], Direction::Right));
            }

            // a window that niri no longer shows can't be placed, skip it
            find(current, *id)?;

            // Direct right-consume shortcut: avoids dragging a stray window left across finalized
            // columns or shuffling the neighboring column when one right-consume finishes the column.
            if row == 0
                && let Some(here) = here
                && here.len() == 1
                && let Some(next_col) = current.get(column + 1)
                && next_col.len() + 1 == wanted.len()
                && wanted[..next_col.len()] == next_col[..]
                && wanted[next_col.len()] == here[0]
            {
                return Some((here[0], Direction::Right));
            }

            return Some((*id, Direction::Left));
        }

        if let Some(here) = current.get(column)
            && here.len() > wanted.len()
        {
            return Some((here[here.len() - 1], Direction::Right));
        }
    }
    None
}

/// True when no window sits in a slot the grid would not choose for it, i.e. `current` already is a
/// valid grid arrangement. A drift (e.g. a fullscreen round trip) breaks this.
fn is_grid_conforming(shape: &GridShape, current: &Columns) -> bool {
    let target = shape.physical_target(&shape.fill_order(&shape.oriented(current)));
    next_step(current, &target).is_none()
}

/// The fill order from before a change, filtered to the windows still on the workspace, with
/// windows miri had not seen yet going last.
fn order_from_before(shape: &GridShape, before: &Columns, current: &Columns) -> Vec<u64> {
    let present = |id: &u64| current.iter().flatten().any(|other| other == id);
    let mut order: Vec<u64> = shape
        .fill_order(&shape.oriented(before))
        .into_iter()
        .filter(present)
        .collect();
    // windows miri had not seen yet go last, in the order they appear
    for id in shape.fill_order(&shape.oriented(current)) {
        if !order.contains(&id) {
            order.push(id);
        }
    }
    order
}

/// Tiled columns of a workspace as miri last saw it.
pub fn columns_of(workspace: &MiriWorkspace) -> Columns {
    let mut positioned: Vec<((usize, usize), u64)> = workspace
        .windows
        .iter()
        .filter(|window| !window.is_floating)
        .filter_map(|window| window.position.map(|position| (position, window.id)))
        .collect();
    positioned.sort();
    group_into_columns(positioned)
}

fn group_into_columns(positioned: Vec<((usize, usize), u64)>) -> Columns {
    let mut columns: Columns = Vec::new();
    let mut last_column = None;
    for ((column, _), id) in positioned {
        if last_column != Some(column) {
            columns.push(Vec::new());
            last_column = Some(column);
        }
        columns.last_mut().expect("just pushed").push(id);
    }
    columns
}

fn tiled_columns(socket: &mut Socket, workspace_id: u64) -> Option<Columns> {
    let Ok(Ok(Response::Windows(windows))) = socket.send(Request::Windows) else {
        eprintln!("[grid]: could not get windows from niri");
        return None;
    };
    let mut positioned: Vec<((usize, usize), u64)> = windows
        .iter()
        .filter(|window| window.workspace_id == Some(workspace_id) && !window.is_floating)
        .filter_map(|window| window.layout.pos_in_scrolling_layout.map(|pos| (pos, window.id)))
        .collect();
    positioned.sort();
    Some(group_into_columns(positioned))
}

fn focused_window_id(socket: &mut Socket) -> Option<u64> {
    match socket.send(Request::FocusedWindow) {
        Ok(Ok(Response::FocusedWindow(window))) => window.map(|window| window.id),
        _ => None,
    }
}

/// What changed on the workspace before it is arranged again.
#[derive(Debug, Clone, Copy)]
pub enum GridChange<'a> {
    /// a window joined the workspace; `focused_before` is the window that had focus before it and
    /// `arrival` how the window came, since a moved window follows `when_full_on_move`
    Gained {
        window: u64,
        focused_before: Option<u64>,
        arrival: Arrival,
    },
    /// a window left; `before` are the physical columns as they were before it left, when known
    Lost { before: Option<&'a Columns> },
    /// rebuild the grid from the current order
    Rearrange,
    /// rebuild the grid only while its columns deviate from the grid; when they already match,
    /// widths and focus are left alone so reacting to our own rearrangement does not loop.
    /// `before` are the columns as they were before the drift: a drift (e.g. a fullscreen round
    /// trip) scrambles the physical slots, so the order read from the live layout alone can swap
    /// windows between rows. `trust_before` marks the burst as a fullscreen cycle: then the order
    /// from before wins even for a layout that still looks like a grid, because niri may have
    /// restored it with the rows swapped. Without it, `before` is only used while the live layout
    /// is not a valid grid, so a manual reordering by the user is not undone.
    Reconcile {
        before: Option<&'a Columns>,
        trust_before: bool,
    },
}

/// The order to lay the windows out in: read from `before` (the workspace before it lost a window) when given,
/// otherwise from the current layout, placing a newly gained window according to `shape.new_window`.
pub fn arrange_order(shape: &GridShape, current: &Columns, change: &GridChange) -> Vec<u64> {
    match change {
        GridChange::Gained {
            window, focused_before, ..
        } => {
            // read the grid without the new window: niri opens it as a column somewhere in the middle, which
            // would shift the column index of everything to its right
            let without_new: Columns = current
                .iter()
                .map(|ids| ids.iter().copied().filter(|id| id != window).collect::<Vec<u64>>())
                .filter(|ids| !ids.is_empty())
                .collect();
            let present = current.iter().flatten().any(|id| id == window);
            let mut order = shape.fill_order(&shape.oriented(&without_new));
            if present {
                match shape.new_window {
                    GridNewWindow::Last => order.push(*window),
                    GridNewWindow::First => order.insert(0, *window),
                    GridNewWindow::AfterFocused => match *focused_before {
                        Some(focused) if focused != *window && order.contains(&focused) => {
                            let index = order.iter().position(|id| *id == focused).expect("just found") + 1;
                            order.insert(index, *window);
                        }
                        _ => order.push(*window),
                    },
                }
            }
            order
        }
        GridChange::Lost { before: Some(before) } => order_from_before(shape, before, current),
        GridChange::Reconcile {
            before: Some(before),
            trust_before,
        } if *trust_before || !is_grid_conforming(shape, current) => order_from_before(shape, before, current),
        GridChange::Lost { before: None } | GridChange::Rearrange | GridChange::Reconcile { .. } => {
            shape.fill_order(&shape.oriented(current))
        }
    }
}

/// True when the sum of column `tile_size.0` values across `target` fits within `output_width`
/// (with a small tolerance for rounding; gaps and struts only shrink the tile sum below `output_width`).
pub fn columns_fit_output(windows: &[niri_ipc::Window], target: &Columns, output_width: f64) -> bool {
    if output_width <= 0.0 || target.is_empty() {
        return false;
    }
    let mut total = 0.0;
    for column in target {
        let Some(rep) = column.first() else {
            continue;
        };
        let Some(window) = windows.iter().find(|w| w.id == *rep) else {
            return false;
        };
        if window.layout.tile_size.0 <= 0.0 {
            return false;
        }
        total += window.layout.tile_size.0;
    }
    total <= output_width + 2.0
}

fn live_output_width(output: Option<&str>, socket: &mut Socket) -> Option<f64> {
    let name = output?;
    let info = get_output(socket, name)?;
    OutputDescriptor::from_niri_output(&info)
        .logical_size
        .map(|(w, _)| f64::from(w))
}

fn workspace_windows(socket: &mut Socket, workspace_id: u64) -> Option<Vec<niri_ipc::Window>> {
    let Ok(Ok(Response::Windows(windows))) = socket.send(Request::Windows) else {
        return None;
    };
    Some(
        windows
            .into_iter()
            .filter(|w| w.workspace_id == Some(workspace_id) && !w.is_floating)
            .collect(),
    )
}

pub fn arrange_grid(
    workspace_id: u64,
    output: Option<&str>,
    change: GridChange,
    config: &GridConfig,
    socket: &mut Socket,
) -> Option<ScrollBack> {
    let shape = GridShape::for_live_output(config, output, socket);
    let columns = tiled_columns(socket, workspace_id)?;
    let window_count: usize = columns.iter().map(Vec::len).sum();
    if window_count == 0 {
        return None;
    }
    // with `when_full = "add-row"` a workspace that holds more than the configured grid grows a
    // further row instead of pushing columns off screen; see [`GridShape::grown_to_fit`]
    let shape = shape.grown_to_fit(window_count, shape.when_full_for(&change));

    let target = shape.physical_target(&arrange_order(&shape, &columns, &change));
    let focused = focused_window_id(socket);
    let width = shape.column_width_percentage(target.len());

    // When the grid gains columns and existing columns need to shrink (e.g. 50% -> 33%), send
    // SetWindowWidth before ConsumeOrExpel so Wayland clients start redrawing at the narrower
    // width immediately in parallel with column arrangement.
    if !matches!(change, GridChange::Reconcile { .. }) && target.len() > columns.len() {
        for column in &columns {
            if let Some(first) = column.first() {
                send_action(
                    socket,
                    Action::SetWindowWidth {
                        id: Some(*first),
                        change: SizeChange::SetProportion(width),
                    },
                );
            }
        }
    }

    // every step moves a window by at most one column, so this bound is generous
    let mut current = columns;
    let mut moved = false;
    for _ in 0..(4 * window_count * window_count + 16) {
        let Some((id, direction)) = next_step(&current, &target) else {
            break;
        };
        moved = true;
        let action = match direction {
            Direction::Left => Action::ConsumeOrExpelWindowLeft { id: Some(id) },
            Direction::Right => Action::ConsumeOrExpelWindowRight { id: Some(id) },
        };
        send_action(socket, action);
        current = tiled_columns(socket, workspace_id)?;
    }
    if next_step(&current, &target).is_some() {
        eprintln!(
            "[grid]: gave up arranging workspace {}: {:?} != {:?}",
            workspace_id, current, target
        );
    }
    // a reconcile that found nothing to move leaves the workspace untouched: this is what stops the
    // layout events our own rearrangement triggers from bouncing back into another arrangement
    if matches!(change, GridChange::Reconcile { .. }) && !moved {
        return None;
    }

    for column in &target {
        send_action(
            socket,
            Action::SetWindowWidth {
                id: Some(column[0]),
                change: SizeChange::SetProportion(width),
            },
        );
        for id in column {
            send_action(socket, Action::ResetWindowHeight { id: Some(*id) });
        }
    }

    if let Some(focused) = focused {
        // While arranging, the new window briefly had a column of its own further right, and niri scrolled the
        // view to show it. When every column now fits on screen, scroll back to the first column: focusing it
        // brings the view to the left edge, and focusing the window again no longer scrolls since it is visible.
        // Only on the focused workspace, focusing a window elsewhere would switch workspaces.
        let focused_column = target.iter().position(|column| column.contains(&focused));
        if target.len() <= shape.max_columns && focused_column.is_some_and(|column| column > 0) {
            let output_width = live_output_width(output, socket);
            // If all target columns already fit within the output width (e.g. a window joined an
            // existing column so no column had to shrink), scroll back immediately on frame 0 so
            // niri cancels the rightward scroll before it becomes visible.
            if let Some(out_w) = output_width
                && let Some(ws_windows) = workspace_windows(socket, workspace_id)
                && columns_fit_output(&ws_windows, &target, out_w)
            {
                send_action(socket, Action::FocusWindow { id: target[0][0] });
                send_action(socket, Action::FocusWindow { id: focused });
                return None;
            }
            // Otherwise columns are still resizing; hand the scroll-back to the main loop, which
            // fires it as soon as WindowLayoutsChanged reports the shrunk tile_size.0 (or on the
            // safety fallback deadline).
            return Some(ScrollBack {
                workspace_id,
                focused,
                first: target[0][0],
                target,
                output_width,
            });
        } else if focused_window_id(socket) != Some(focused) {
            send_action(socket, Action::FocusWindow { id: focused });
        }
    }
    None
}

/// A scroll-back waiting for resizing columns to commit their narrower `tile_size.0`.
/// The main loop fires it as soon as `WindowLayoutsChanged` shows every column fits on screen
/// (or on [`SCROLL_SETTLE`] as a fallback), and only while nothing has changed in between.
#[derive(Debug, Clone)]
pub struct ScrollBack {
    pub workspace_id: u64,
    /// the window that should hold focus once the view is scrolled back
    pub focused: u64,
    /// a window of the first column; focusing it brings the view to the left edge
    pub first: u64,
    /// the arrangement the scroll-back was planned against
    pub target: Columns,
    /// logical width of the output, used to detect when columns have finished shrinking
    pub output_width: Option<f64>,
}

/// True while a [`ScrollBack`] is still both safe and wanted: the window that should regain focus
/// still has it, and the workspace still shows the arrangement the scroll-back was planned against.
pub fn scroll_back_still_valid(socket: &mut Socket, scroll_back: &ScrollBack) -> bool {
    focused_window_id(socket) == Some(scroll_back.focused)
        && tiled_columns(socket, scroll_back.workspace_id).as_ref() == Some(&scroll_back.target)
}

/// Safety fallback deadline for [`ScrollBack`] when a client is slow to commit a resize or output
/// width is unknown; in the normal case `WindowLayoutsChanged` triggers scroll-back much sooner.
pub const SCROLL_SETTLE: Duration = Duration::from_millis(350);

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::config::GridOutputConfig;

    fn shape_with(
        max_rows: usize,
        max_columns: usize,
        fill: GridFill,
        direction: GridDirection,
        new_window: GridNewWindow,
    ) -> GridShape {
        GridShape {
            max_rows,
            max_columns,
            fill,
            direction,
            new_window,
            when_full: GridWhenFull::AddColumn,
            when_full_on_move: GridWhenFull::AddColumn,
        }
    }

    fn shape(max_rows: usize, max_columns: usize, fill: GridFill) -> GridShape {
        shape_with(
            max_rows,
            max_columns,
            fill,
            GridDirection::LeftToRight,
            GridNewWindow::Last,
        )
    }

    /// niri's consume-or-expel by window id, as observed on niri 26.04: a window alone in its column joins the
    /// neighbouring column at the bottom; a window sharing its column is expelled into a new column next to it.
    fn simulate(columns: &mut Columns, id: u64, direction: Direction) {
        let (column, row) = find(columns, id).expect("window exists");
        let alone = columns[column].len() == 1;
        match (direction, alone) {
            (Direction::Left, true) if column > 0 => {
                columns.remove(column);
                columns[column - 1].push(id);
            }
            (Direction::Right, true) if column + 1 < columns.len() => {
                columns.remove(column);
                columns[column].push(id);
            }
            (_, true) => {}
            (Direction::Left, false) => {
                columns[column].remove(row);
                columns.insert(column, vec![id]);
            }
            (Direction::Right, false) => {
                columns[column].remove(row);
                columns.insert(column + 1, vec![id]);
            }
        }
    }

    fn arrange_simulated(mut columns: Columns, target: &Columns) -> (Columns, usize) {
        let window_count: usize = columns.iter().map(Vec::len).sum();
        let mut steps = 0;
        while let Some((id, direction)) = next_step(&columns, target) {
            simulate(&mut columns, id, direction);
            steps += 1;
            assert!(steps <= 4 * window_count * window_count + 16, "no convergence");
        }
        (columns, steps)
    }

    #[test]
    fn rows_fill_a_column_before_starting_the_next() {
        let grid = shape(2, 3, GridFill::Rows);
        let order: Vec<u64> = (1..=7).collect();
        assert_eq!(grid.target(&order), vec![vec![1, 2], vec![3, 4], vec![5, 6], vec![7]]);
    }

    #[test]
    fn columns_fill_a_row_across_the_screen_first() {
        let grid = shape(2, 3, GridFill::Columns);
        assert_eq!(grid.target(&[1, 2, 3]), vec![vec![1], vec![2], vec![3]]);
        assert_eq!(grid.target(&[1, 2, 3, 4]), vec![vec![1, 4], vec![2], vec![3]]);
        assert_eq!(
            grid.target(&[1, 2, 3, 4, 5, 6, 7, 8, 9]),
            vec![vec![1, 4], vec![2, 5], vec![3, 6], vec![7, 8], vec![9]]
        );
    }

    #[test]
    fn snake_fills_the_second_row_from_the_right() {
        let grid = shape(2, 2, GridFill::Snake);
        assert_eq!(grid.target(&[1]), vec![vec![1]]);
        assert_eq!(grid.target(&[1, 2]), vec![vec![1], vec![2]]);
        assert_eq!(grid.target(&[1, 2, 3]), vec![vec![1], vec![2, 3]]);
        assert_eq!(grid.target(&[1, 2, 3, 4]), vec![vec![1, 4], vec![2, 3]]);

        let grid = shape(2, 3, GridFill::Snake);
        assert_eq!(grid.target(&[1, 2, 3, 4]), vec![vec![1], vec![2], vec![3, 4]]);
        assert_eq!(grid.target(&[1, 2, 3, 4, 5]), vec![vec![1], vec![2, 5], vec![3, 4]]);
        assert_eq!(
            grid.target(&[1, 2, 3, 4, 5, 6]),
            vec![vec![1, 6], vec![2, 5], vec![3, 4]]
        );
        assert_eq!(
            grid.target(&[1, 2, 3, 4, 5, 6, 7, 8, 9]),
            vec![vec![1, 6], vec![2, 5], vec![3, 4], vec![7, 8], vec![9]]
        );
    }

    #[test]
    fn snake_reads_back_in_fill_order() {
        for (max_rows, max_columns) in [(2, 2), (2, 3), (3, 2)] {
            let grid = shape(max_rows, max_columns, GridFill::Snake);
            for n in 1..=9u64 {
                let order: Vec<u64> = (1..=n).collect();
                let target = grid.target(&order);
                assert_eq!(
                    grid.fill_order(&target),
                    order,
                    "shape ({}, {}), n = {}",
                    max_rows,
                    max_columns,
                    n
                );
            }
        }
    }

    #[test]
    fn column_width_shares_the_screen_up_to_max_columns() {
        let grid = shape(2, 3, GridFill::Rows);
        assert_eq!(grid.column_width_percentage(1), 100.0);
        assert_eq!(grid.column_width_percentage(2), 50.0);
        assert_eq!(grid.column_width_percentage(5), 100.0 / 3.0);
    }

    #[test]
    fn add_row_grows_the_grid_downward_instead_of_off_screen() {
        // snake 2x2 with when_full = "add-row": the fifth window opens a third row instead of a
        // column that scrolls off screen; the new row runs back right to left like the second, so
        // the window sits under the one on the right; the windows just get shorter
        let mut grid = shape(2, 2, GridFill::Snake);
        grid.when_full = GridWhenFull::AddRow;
        let grown = grid.grown_to_fit(5, grid.when_full);
        assert_eq!(grown.max_rows, 3);
        assert_eq!(grown.max_columns, 2);

        // niri opened the fifth window as a column of its own on the right
        let current = vec![vec![1, 4], vec![2, 3], vec![5]];
        let change = GridChange::Gained {
            window: 5,
            focused_before: None,
            arrival: Arrival::Opened,
        };
        let order = arrange_order(&grown, &current, &change);
        assert_eq!(order, vec![1, 2, 3, 4, 5]);
        let target = grown.physical_target(&order);
        assert_eq!(target, vec![vec![1, 4], vec![2, 3, 5]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn snake_rows_after_the_first_all_run_back_right_to_left() {
        // every row after the first continues right to left, also a third one
        let grid = shape(3, 2, GridFill::Snake);
        let target = grid.target(&(1..=6).collect::<Vec<u64>>());
        assert_eq!(target, vec![vec![1, 4, 6], vec![2, 3, 5]]);
        // with a half-filled third row the window sits on the right, under the one before it
        let grid = shape(3, 2, GridFill::Snake);
        assert_eq!(
            grid.target(&(1..=5).collect::<Vec<u64>>()),
            vec![vec![1, 4], vec![2, 3, 5]]
        );
    }

    #[test]
    fn add_row_shrinks_back_when_a_window_closes() {
        let mut grid = shape(2, 2, GridFill::Snake);
        grid.when_full = GridWhenFull::AddRow;
        // a third row was grown for the fifth window; it closed
        let before = vec![vec![1, 4], vec![2, 3, 5]];
        let current = vec![vec![1, 4], vec![2, 5]];
        assert_eq!(grid.grown_to_fit(4, grid.when_full), grid, "four windows fit 2x2 again");
        let change = GridChange::Lost { before: Some(&before) };
        let order = arrange_order(&grid, &current, &change);
        assert_eq!(order, vec![1, 2, 4, 5]);
        let target = grid.physical_target(&order);
        assert_eq!(target, vec![vec![1, 5], vec![2, 4]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn the_move_policy_grows_the_grid_only_where_it_is_add_row() {
        let mut grid = shape(2, 2, GridFill::Snake);
        grid.when_full = GridWhenFull::NextWorkspace;
        grid.when_full_on_move = GridWhenFull::AddRow;

        let moved = GridChange::Gained {
            window: 5,
            focused_before: None,
            arrival: Arrival::MovedIn,
        };
        let opened = GridChange::Gained {
            window: 5,
            focused_before: None,
            arrival: Arrival::Opened,
        };
        assert_eq!(grid.when_full_for(&moved), GridWhenFull::AddRow);
        assert_eq!(grid.when_full_for(&opened), GridWhenFull::NextWorkspace);
        // an opened window bounces to another workspace, so nothing grows; a moved one does
        assert_eq!(grid.grown_to_fit(5, grid.when_full_for(&opened)), grid);
        assert_eq!(grid.grown_to_fit(5, grid.when_full_for(&moved)).max_rows, 3);
        // a plain rearrange follows when_full
        assert_eq!(grid.when_full_for(&GridChange::Rearrange), GridWhenFull::NextWorkspace);
    }

    #[test]
    fn add_row_keeps_add_column_the_default_for_other_policies() {
        // without the policy, an overfull grid keeps its configured shape and scrolls
        let grid = shape(2, 2, GridFill::Snake);
        assert_eq!(grid.grown_to_fit(5, GridWhenFull::AddColumn), grid);
        assert_eq!(grid.grown_to_fit(5, GridWhenFull::NextWorkspace), grid);
        assert_eq!(grid.grown_to_fit(4, GridWhenFull::AddRow), grid);
    }

    #[test]
    fn fill_order_reads_the_grid_back_and_puts_the_new_window_last() {
        let rows = shape(2, 3, GridFill::Rows);
        // niri opened window 9 next to the focused window 2
        let current = vec![vec![1], vec![2], vec![9], vec![3]];
        let change = GridChange::Gained {
            window: 9,
            focused_before: None,
            arrival: Arrival::Opened,
        };
        assert_eq!(arrange_order(&rows, &current, &change), vec![1, 2, 3, 9]);

        let columns = shape(2, 3, GridFill::Columns);
        let current = vec![vec![1, 4], vec![2, 5], vec![3], vec![7, 8]];
        assert_eq!(columns.fill_order(&current), vec![1, 2, 3, 4, 5, 7, 8]);
    }

    #[test]
    fn a_new_window_joins_the_next_free_slot() {
        let grid = shape(2, 3, GridFill::Rows);
        let current = vec![vec![1, 2], vec![9], vec![3]];
        let change = GridChange::Gained {
            window: 9,
            focused_before: None,
            arrival: Arrival::Opened,
        };
        let order = arrange_order(&grid, &current, &change);
        assert_eq!(order, vec![1, 2, 3, 9]);
        let target = grid.physical_target(&order);
        assert_eq!(target, vec![vec![1, 2], vec![3, 9]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn windows_move_up_after_one_closes() {
        let grid = shape(2, 3, GridFill::Rows);
        // window 2 closed out of [1,2] [3,4] [5]
        let current = vec![vec![1], vec![3, 4], vec![5]];
        let target = grid.physical_target(&arrange_order(&grid, &current, &GridChange::Rearrange));
        assert_eq!(target, vec![vec![1, 3], vec![4, 5]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn every_arrangement_converges_to_the_target() {
        // all ways to split 1..=n windows into columns, for both fills, directions and new-window modes
        fn splits(ids: &[u64]) -> Vec<Columns> {
            if ids.is_empty() {
                return vec![vec![]];
            }
            let mut result = Vec::new();
            for take in 1..=ids.len() {
                for mut rest in splits(&ids[take..]) {
                    rest.insert(0, ids[..take].to_vec());
                    result.push(rest);
                }
            }
            result
        }
        let permutations: Vec<Vec<u64>> = vec![
            vec![1, 2, 3, 4, 5, 6],
            vec![6, 5, 4, 3, 2, 1],
            vec![3, 1, 6, 2, 5, 4],
            vec![2, 4, 6, 1, 3, 5],
        ];
        for fill in [GridFill::Rows, GridFill::Columns, GridFill::Snake] {
            for direction in [GridDirection::LeftToRight, GridDirection::RightToLeft] {
                for new_window in [GridNewWindow::Last, GridNewWindow::First, GridNewWindow::AfterFocused] {
                    for (max_rows, max_columns) in [(1, 1), (2, 2), (2, 3), (3, 2), (4, 4)] {
                        let grid = shape_with(max_rows, max_columns, fill, direction, new_window);
                        for permutation in &permutations {
                            for count in 1..=permutation.len() {
                                for current in splits(&permutation[..count]) {
                                    let gained = GridChange::Gained {
                                        window: permutation[count - 1],
                                        focused_before: Some(permutation[0]),
                                        arrival: Arrival::Opened,
                                    };
                                    for change in [
                                        gained,
                                        GridChange::Rearrange,
                                        GridChange::Reconcile {
                                            before: None,
                                            trust_before: false,
                                        },
                                    ] {
                                        let target = grid.physical_target(&arrange_order(&grid, &current, &change));
                                        let (arranged, _) = arrange_simulated(current.clone(), &target);
                                        assert_eq!(
                                            arranged, target,
                                            "from {:?} with {:?} and {:?}",
                                            current, grid, change
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_new_window_in_the_middle_does_not_shift_the_row_wise_order() {
        let grid = shape(2, 3, GridFill::Columns);
        // [1,4] [2] [3]; niri opened 5 next to the focused window 2
        let current = vec![vec![1, 4], vec![2], vec![5], vec![3]];
        let change = GridChange::Gained {
            window: 5,
            focused_before: None,
            arrival: Arrival::Opened,
        };
        let order = arrange_order(&grid, &current, &change);
        assert_eq!(order, vec![1, 2, 3, 4, 5]);
        assert_eq!(grid.physical_target(&order), vec![vec![1, 4], vec![2, 5], vec![3]]);
    }

    #[test]
    fn closing_keeps_the_row_wise_order_from_before() {
        let grid = shape(2, 3, GridFill::Columns);
        let before = vec![vec![1, 4], vec![2, 5], vec![3, 6], vec![7]];
        // 2 closed; niri moved 5 up into its place
        let current = vec![vec![1, 4], vec![5], vec![3, 6], vec![7]];
        let change = GridChange::Lost { before: Some(&before) };
        let order = arrange_order(&grid, &current, &change);
        assert_eq!(order, vec![1, 3, 4, 5, 6, 7]);
        let target = grid.physical_target(&order);
        assert_eq!(target, vec![vec![1, 5], vec![3, 6], vec![4, 7]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn an_arranged_grid_needs_no_steps() {
        let grid = shape(2, 3, GridFill::Columns);
        let current = vec![vec![1, 4], vec![2], vec![3]];
        let target = grid.physical_target(&arrange_order(&grid, &current, &GridChange::Rearrange));
        assert_eq!(arrange_simulated(current, &target).1, 0);
    }

    #[test]
    fn a_reconcile_pulls_a_fullscreen_leftover_back_into_the_grid() {
        // snake, 2x2: the grid is [1] [2/3]; window 3 round-tripped fullscreen and stayed in a
        // column of its own on the right, like niri leaves it after `fullscreen-window`
        let grid = shape(2, 2, GridFill::Snake);
        let current = vec![vec![1], vec![2], vec![3]];
        assert!(next_step(&current, &grid.physical_target(&[1, 2, 3])).is_some());
        let change = GridChange::Reconcile {
            before: None,
            trust_before: false,
        };
        let target = grid.physical_target(&arrange_order(&grid, &current, &change));
        assert_eq!(target, vec![vec![1], vec![2, 3]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
        // once arranged, a reconcile finds nothing left to do
        let arranged = arrange_simulated(target.clone(), &target).0;
        assert_eq!(arrange_simulated(arranged.clone(), &target).1, 0);
    }

    #[test]
    fn a_reconcile_keeps_the_order_from_before_the_drift() {
        // snake, 2x2: the grid was [1/4] [2/3]; window 2 round-tripped fullscreen and niri
        // left the columns as [1/4] [3] [2]. Read from the live layout alone, the order would
        // be 1,3,4,2 and swap windows 2 and 3 between the rows.
        let grid = shape(2, 2, GridFill::Snake);
        let live = vec![vec![1, 4], vec![3], vec![2]];
        let before = vec![vec![1, 4], vec![2, 3]];
        assert!(!is_grid_conforming(&grid, &live));
        let change = GridChange::Reconcile {
            before: Some(&before),
            trust_before: false,
        };
        let target = grid.physical_target(&arrange_order(&grid, &live, &change));
        assert_eq!(target, before);
        assert_eq!(arrange_simulated(live, &target).0, target);
    }

    #[test]
    fn a_reconcile_of_an_arranged_grid_ignores_a_stale_order() {
        // the layout events of our own rearrangement arrive after it succeeded: the live layout
        // is a valid grid again, so a drift order from before must not reshuffle anything
        let grid = shape(2, 2, GridFill::Snake);
        let arranged = vec![vec![1, 4], vec![2, 3]];
        let stale = vec![vec![1, 4], vec![3], vec![2]];
        assert!(is_grid_conforming(&grid, &arranged));
        let change = GridChange::Reconcile {
            before: Some(&stale),
            trust_before: false,
        };
        let target = grid.physical_target(&arrange_order(&grid, &arranged, &change));
        assert_eq!(target, arranged);
    }

    #[test]
    fn a_trusted_reconcile_fixes_rows_a_fullscreen_exit_left_swapped() {
        // snake, 2x2: the grid was [1/4] [2/3]; window 3 round-tripped fullscreen and niri
        // restored the column as [3/2] — a valid grid, but with the rows swapped against the
        // order from before. A fullscreen cycle trusts that order, so the swap is undone.
        let grid = shape(2, 2, GridFill::Snake);
        let live = vec![vec![1, 4], vec![3, 2]];
        let before = vec![vec![1, 4], vec![2, 3]];
        assert!(is_grid_conforming(&grid, &live));
        let change = GridChange::Reconcile {
            before: Some(&before),
            trust_before: true,
        };
        let target = grid.physical_target(&arrange_order(&grid, &live, &change));
        assert_eq!(target, before);
        assert_eq!(arrange_simulated(live, &target).0, target);
        // once the rows are fixed, re-checking with the same order changes nothing
        let arranged = arrange_simulated(target.clone(), &target).0;
        assert_eq!(arrange_simulated(arranged.clone(), &target).1, 0);
    }

    #[test]
    fn right_to_left_mirrors_the_columns() {
        let grid = shape_with(2, 3, GridFill::Rows, GridDirection::RightToLeft, GridNewWindow::Last);
        let order: Vec<u64> = (1..=5).collect();
        assert_eq!(grid.physical_target(&order), vec![vec![5], vec![3, 4], vec![1, 2]]);
    }

    #[test]
    fn right_to_left_puts_a_gained_window_in_the_next_free_slot() {
        let grid = shape_with(2, 3, GridFill::Rows, GridDirection::RightToLeft, GridNewWindow::Last);
        let current = vec![vec![3, 4], vec![9], vec![1, 2]];
        let change = GridChange::Gained {
            window: 9,
            focused_before: None,
            arrival: Arrival::Opened,
        };
        let order = arrange_order(&grid, &current, &change);
        assert_eq!(order, vec![1, 2, 3, 4, 9]);
        let target = grid.physical_target(&order);
        assert_eq!(target, vec![vec![9], vec![3, 4], vec![1, 2]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn a_gained_window_can_go_first() {
        let grid = shape_with(2, 3, GridFill::Rows, GridDirection::LeftToRight, GridNewWindow::First);
        let current = vec![vec![1, 2], vec![3], vec![9]];
        let change = GridChange::Gained {
            window: 9,
            focused_before: None,
            arrival: Arrival::Opened,
        };
        let order = arrange_order(&grid, &current, &change);
        assert_eq!(order, vec![9, 1, 2, 3]);
        let target = grid.physical_target(&order);
        assert_eq!(target, vec![vec![9, 1], vec![2, 3]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn a_gained_window_can_go_after_the_focused_window() {
        let grid = shape_with(
            2,
            3,
            GridFill::Rows,
            GridDirection::LeftToRight,
            GridNewWindow::AfterFocused,
        );
        let current = vec![vec![1, 2], vec![3, 4], vec![9]];
        let change = GridChange::Gained {
            window: 9,
            focused_before: Some(2),
            arrival: Arrival::Opened,
        };
        let order = arrange_order(&grid, &current, &change);
        assert_eq!(order, vec![1, 2, 9, 3, 4]);
        let target = grid.physical_target(&order);
        assert_eq!(target, vec![vec![1, 2], vec![9, 3], vec![4]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn a_gained_window_after_no_or_unknown_focus_goes_last() {
        let grid = shape_with(
            2,
            3,
            GridFill::Rows,
            GridDirection::LeftToRight,
            GridNewWindow::AfterFocused,
        );
        let current = vec![vec![1, 2], vec![9]];
        for focused_before in [None, Some(42), Some(9)] {
            let change = GridChange::Gained {
                window: 9,
                focused_before,
                arrival: Arrival::Opened,
            };
            assert_eq!(arrange_order(&grid, &current, &change), vec![1, 2, 9]);
        }
    }

    #[test]
    fn output_settings_override_the_defaults() {
        let mut outputs = HashMap::new();
        outputs.insert(
            "eDP-1".to_string(),
            GridOutputConfig {
                max_rows: None,
                max_columns: Some(2),
                fill: Some(GridFill::Columns),
                ..Default::default()
            },
        );
        let config = GridConfig {
            max_rows: 3,
            max_columns: 4,
            fill: GridFill::Rows,
            outputs,
            ..Default::default()
        };
        assert_eq!(
            GridShape::for_output(&config, Some("edp-1")),
            shape(3, 2, GridFill::Columns)
        );
        assert_eq!(
            GridShape::for_output(&config, Some("DP-9")),
            shape(3, 4, GridFill::Rows)
        );
        assert_eq!(GridShape::for_output(&config, None), shape(3, 4, GridFill::Rows));
    }

    #[test]
    fn output_rules_match_by_hardware_id_regardless_of_port() {
        let acer_dp7 = OutputDescriptor {
            name: "DP-7".to_string(),
            make: Some("Acer Technologies".to_string()),
            model: Some("XB323U".to_string()),
            serial: Some("TKWEE0018521".to_string()),
            logical_size: Some((2560, 1440)),
            physical_size_mm: Some((710, 400)),
        };
        let acer_dp9 = OutputDescriptor {
            name: "DP-9".to_string(),
            ..acer_dp7.clone()
        };
        let laptop = OutputDescriptor {
            name: "eDP-1".to_string(),
            make: Some("Lenovo Group Limited".to_string()),
            model: Some("0x403A".to_string()),
            serial: None,
            logical_size: Some((1920, 1200)),
            physical_size_mm: Some((300, 190)),
        };

        let config = GridConfig {
            max_rows: 2,
            max_columns: 3,
            fill: GridFill::Columns,
            output_rules: vec![
                GridOutputRule {
                    output: Some("Acer Technologies XB323U TKWEE0018521".to_string()),
                    max_columns: Some(4),
                    ..Default::default()
                },
                GridOutputRule {
                    output: Some("Lenovo Group Limited 0x403A".to_string()),
                    max_columns: Some(2),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            GridShape::for_output_descriptor(&config, Some(&acer_dp7)).max_columns,
            4
        );
        assert_eq!(
            GridShape::for_output_descriptor(&config, Some(&acer_dp9)).max_columns,
            4
        );
        assert_eq!(GridShape::for_output_descriptor(&config, Some(&laptop)).max_columns, 2);
    }

    #[test]
    fn output_rules_match_by_resolution_and_diagonal_with_specificity_priority() {
        let acer = OutputDescriptor {
            name: "DP-7".to_string(),
            make: Some("Acer Technologies".to_string()),
            model: Some("XB323U".to_string()),
            serial: Some("TKWEE0018521".to_string()),
            logical_size: Some((2560, 1440)),
            physical_size_mm: Some((710, 400)), // ~32.1"
        };
        let other_qhd = OutputDescriptor {
            name: "DP-8".to_string(),
            make: Some("Dell Inc.".to_string()),
            model: Some("U2720Q".to_string()),
            serial: Some("XYZ".to_string()),
            logical_size: Some((2560, 1440)),
            physical_size_mm: Some((600, 340)), // ~27.2"
        };
        let laptop = OutputDescriptor {
            name: "eDP-1".to_string(),
            make: Some("Lenovo Group Limited".to_string()),
            model: Some("0x403A".to_string()),
            serial: None,
            logical_size: Some((1920, 1200)),
            physical_size_mm: Some((300, 190)), // ~14.0"
        };

        let config = GridConfig {
            max_rows: 2,
            max_columns: 3,
            fill: GridFill::Columns,
            output_rules: vec![
                // General resolution/size rules
                GridOutputRule {
                    max_width: Some(1920),
                    max_diagonal: Some(16.0),
                    max_columns: Some(2),
                    ..Default::default()
                },
                GridOutputRule {
                    min_width: Some(2560),
                    max_columns: Some(3),
                    fill: Some(GridFill::Rows),
                    ..Default::default()
                },
                // Specific hardware rule beats the general min_width rule even though it appears later
                GridOutputRule {
                    output: Some("Acer Technologies XB323U TKWEE0018521".to_string()),
                    max_columns: Some(4),
                    fill: Some(GridFill::Snake),
                    ..Default::default()
                },
                // Empty rule (no matchers) must never match anything
                GridOutputRule {
                    max_columns: Some(1),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            GridShape::for_output_descriptor(&config, Some(&laptop)),
            shape(2, 2, GridFill::Columns)
        );
        assert_eq!(
            GridShape::for_output_descriptor(&config, Some(&other_qhd)),
            shape(2, 3, GridFill::Rows)
        );
        assert_eq!(
            GridShape::for_output_descriptor(&config, Some(&acer)),
            shape(2, 4, GridFill::Snake)
        );
    }

    #[test]
    fn snake_2x2_closing_third_window_moves_fourth_right_in_two_steps() {
        let grid = shape(2, 2, GridFill::Snake);
        let before = vec![vec![1, 4], vec![2, 3]];
        let current = vec![vec![1, 4], vec![2]];
        let order = arrange_order(&grid, &current, &GridChange::Lost { before: Some(&before) });
        assert_eq!(order, vec![1, 2, 4]);
        let target = grid.physical_target(&order);
        assert_eq!(target, vec![vec![1], vec![2, 4]]);

        // Window 4 moves directly right into column 2 in 2 steps without disturbing 1 or 2.
        let step1 = next_step(&current, &target);
        assert_eq!(step1, Some((4, Direction::Right)));
        let mut cols = current.clone();
        simulate(&mut cols, 4, Direction::Right);
        assert_eq!(cols, vec![vec![1], vec![4], vec![2]]);

        let step2 = next_step(&cols, &target);
        assert_eq!(step2, Some((4, Direction::Right)));
        simulate(&mut cols, 4, Direction::Right);
        assert_eq!(cols, target);
        assert_eq!(next_step(&cols, &target), None);
    }

    #[test]
    fn snake_4x4_closing_third_window_preserves_snake_order() {
        let grid = shape(4, 4, GridFill::Snake);
        let before = grid.physical_target(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(before, vec![vec![1, 8], vec![2, 7], vec![3, 6], vec![4, 5]]);
        // Window 3 closes
        let current = vec![vec![1, 8], vec![2, 7], vec![6], vec![4, 5]];
        let order = arrange_order(&grid, &current, &GridChange::Lost { before: Some(&before) });
        assert_eq!(order, vec![1, 2, 4, 5, 6, 7, 8]);
        let target = grid.physical_target(&order);
        assert_eq!(target, vec![vec![1], vec![2, 8], vec![4, 7], vec![5, 6]]);
        let (arranged, steps) = arrange_simulated(current, &target);
        assert_eq!(arranged, target);
        assert_eq!(steps, 8);
    }

    #[test]
    fn columns_fit_output_detects_shrinking_vs_ready_columns() {
        let make_win = |id: u64, width: f64| niri_ipc::Window {
            id,
            title: None,
            app_id: None,
            pid: None,
            workspace_id: Some(1),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: niri_ipc::WindowLayout {
                pos_in_scrolling_layout: Some((1, 1)),
                tile_size: (width, 700.0),
                window_size: (width as i32, 700),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: None,
        };
        let target = vec![vec![1], vec![2], vec![3]];
        let old_widths = vec![make_win(1, 1270.0), make_win(2, 1270.0), make_win(3, 1270.0)];
        assert!(!columns_fit_output(&old_widths, &target, 2560.0));

        let shrunk = vec![make_win(1, 845.0), make_win(2, 845.0), make_win(3, 845.0)];
        assert!(columns_fit_output(&shrunk, &target, 2560.0));
    }
}
