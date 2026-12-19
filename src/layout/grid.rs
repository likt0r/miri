//! Grid layout: windows fill columns of at most `max_rows` windows, and at most `max_columns` columns share
//! the screen; further columns scroll like niri's normal layout.
//!
//! `fill` decides the order in which the grid fills up (max_rows = 2, max_columns = 3):
//!
//! ```text
//! rows:    [1/2] [3/4] [5/6] [7/8] ...   a column fills up before the next one starts
//! columns: [1/4] [2/5] [3/6] [7/8] ...   one row across all columns, then the next row
//! ```
//!
//! The layout is rebuilt from niri's actual state after every step, so it also tidies up after windows close
//! (the remaining windows move up) or were moved around by hand. Every step is a `consume-or-expel` action on a
//! window id, which needs no focus change.

use niri_ipc::{Action, Request, Response, SizeChange, socket::Socket};
use serde::{Deserialize, Serialize};

use crate::config::{GridConfig, GridFill};
use crate::niri_ipc_utils::send_action;
use crate::service_state::MiriWorkspace;

/// Columns of window ids, left to right, each top to bottom.
pub type Columns = Vec<Vec<u64>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridShape {
    pub max_rows: usize,
    pub max_columns: usize,
    pub fill: GridFill,
}

impl GridShape {
    pub fn for_output(config: &GridConfig, output: Option<&str>) -> Self {
        let output_config = output.and_then(|output| {
            config
                .outputs
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(output))
                .map(|(_, output_config)| output_config)
        });
        GridShape {
            max_rows: output_config.and_then(|o| o.max_rows).unwrap_or(config.max_rows).max(1),
            max_columns: output_config
                .and_then(|o| o.max_columns)
                .unwrap_or(config.max_columns)
                .max(1),
            fill: output_config.and_then(|o| o.fill).unwrap_or(config.fill),
        }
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
        }
    }

    /// Sort key that orders windows by where they sit in fill order, given their (column, row).
    fn fill_order_key(&self, column: usize, row: usize) -> (usize, usize, usize) {
        match self.fill {
            GridFill::Rows => (0, column, row),
            GridFill::Columns if column < self.max_columns => (0, row, column),
            GridFill::Columns => (1, column, row),
        }
    }

    /// Windows in fill order. `new_window` goes last, so it takes the next free slot instead of wherever
    /// niri opened it.
    pub fn fill_order(&self, columns: &Columns, new_window: Option<u64>) -> Vec<u64> {
        // read the grid without the new window: niri opens it as a column somewhere in the middle, which would
        // shift the column index of everything to its right
        let without_new: Columns = columns
            .iter()
            .map(|ids| {
                ids.iter()
                    .copied()
                    .filter(|id| Some(*id) != new_window)
                    .collect::<Vec<u64>>()
            })
            .filter(|ids| !ids.is_empty())
            .collect();
        let mut windows: Vec<((usize, usize, usize), u64)> = without_new
            .iter()
            .enumerate()
            .flat_map(|(column, ids)| ids.iter().enumerate().map(move |(row, id)| ((column, row), *id)))
            .map(|((column, row), id)| (self.fill_order_key(column, row), id))
            .collect();
        windows.sort();
        let mut order: Vec<u64> = windows.into_iter().map(|(_, id)| id).collect();
        if let Some(new_window) = new_window {
            if columns.iter().flatten().any(|id| *id == new_window) {
                order.push(new_window);
            }
        }
        order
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

    /// Column width in percent of the screen: the columns share it until there are more than `max_columns`.
    pub fn column_width_percentage(&self, column_count: usize) -> f64 {
        100.0 / column_count.clamp(1, self.max_columns) as f64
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
/// - then the window that belongs in the slot moves left: alone in a column it joins the column to its left
///   (at the bottom), sharing a column it is expelled into a new column to the left. Repeated, that brings it
///   either alone into column i (row 0) or to the bottom of column i (row r > 0).
pub fn next_step(current: &Columns, target: &Columns) -> Option<(u64, Direction)> {
    for (column, wanted) in target.iter().enumerate() {
        for (row, id) in wanted.iter().enumerate() {
            let here = current.get(column);
            if here.and_then(|ids| ids.get(row)) == Some(id) {
                continue;
            }

            if row > 0 {
                if let Some(here) = here {
                    if here.len() > row {
                        return Some((here[here.len() - 1], Direction::Right));
                    }
                }
            }

            // a window that niri no longer shows can't be placed, skip it
            find(current, *id)?;
            return Some((*id, Direction::Left));
        }
    }
    None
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

/// The order to lay the windows out in: read from `before` (the workspace before it lost a window) when given,
/// otherwise from the current layout with `new_window` last.
pub fn arrange_order(
    shape: &GridShape,
    current: &Columns,
    new_window: Option<u64>,
    before: Option<&Columns>,
) -> Vec<u64> {
    let present = |id: &u64| current.iter().flatten().any(|other| other == id);
    match before {
        Some(before) => {
            let mut order: Vec<u64> = shape.fill_order(before, None).into_iter().filter(present).collect();
            // windows miri had not seen yet go last, in the order they appear
            for id in shape.fill_order(current, None) {
                if !order.contains(&id) {
                    order.push(id);
                }
            }
            order
        }
        None => shape.fill_order(current, new_window),
    }
}

pub fn arrange_grid(
    workspace_id: u64,
    output: Option<&str>,
    new_window: Option<u64>,
    before: Option<&Columns>,
    config: &GridConfig,
    socket: &mut Socket,
) {
    let shape = GridShape::for_output(config, output);
    let Some(columns) = tiled_columns(socket, workspace_id) else {
        return;
    };
    let window_count: usize = columns.iter().map(Vec::len).sum();
    if window_count == 0 {
        return;
    }

    let target = shape.target(&arrange_order(&shape, &columns, new_window, before));
    let focused = focused_window_id(socket);

    // every step moves a window by at most one column, so this bound is generous
    let mut current = columns;
    for _ in 0..(4 * window_count * window_count + 16) {
        let Some((id, direction)) = next_step(&current, &target) else {
            break;
        };
        let action = match direction {
            Direction::Left => Action::ConsumeOrExpelWindowLeft { id: Some(id) },
            Direction::Right => Action::ConsumeOrExpelWindowRight { id: Some(id) },
        };
        send_action(socket, action);
        let Some(columns) = tiled_columns(socket, workspace_id) else {
            return;
        };
        current = columns;
    }
    if next_step(&current, &target).is_some() {
        eprintln!(
            "[grid]: gave up arranging workspace {}: {:?} != {:?}",
            workspace_id, current, target
        );
    }

    let width = shape.column_width_percentage(target.len());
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
        if focused_window_id(socket) != Some(focused) {
            send_action(socket, Action::FocusWindow { id: focused });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::config::GridOutputConfig;

    fn shape(max_rows: usize, max_columns: usize, fill: GridFill) -> GridShape {
        GridShape {
            max_rows,
            max_columns,
            fill,
        }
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
    fn column_width_shares_the_screen_up_to_max_columns() {
        let grid = shape(2, 3, GridFill::Rows);
        assert_eq!(grid.column_width_percentage(1), 100.0);
        assert_eq!(grid.column_width_percentage(2), 50.0);
        assert_eq!(grid.column_width_percentage(5), 100.0 / 3.0);
    }

    #[test]
    fn fill_order_reads_the_grid_back_and_puts_the_new_window_last() {
        let rows = shape(2, 3, GridFill::Rows);
        // niri opened window 9 next to the focused window 2
        let current = vec![vec![1], vec![2], vec![9], vec![3]];
        assert_eq!(rows.fill_order(&current, Some(9)), vec![1, 2, 3, 9]);

        let columns = shape(2, 3, GridFill::Columns);
        let current = vec![vec![1, 4], vec![2, 5], vec![3], vec![7, 8]];
        assert_eq!(columns.fill_order(&current, None), vec![1, 2, 3, 4, 5, 7, 8]);
    }

    #[test]
    fn a_new_window_joins_the_next_free_slot() {
        let grid = shape(2, 3, GridFill::Rows);
        let current = vec![vec![1, 2], vec![9], vec![3]];
        let target = grid.target(&grid.fill_order(&current, Some(9)));
        assert_eq!(target, vec![vec![1, 2], vec![3, 9]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn windows_move_up_after_one_closes() {
        let grid = shape(2, 3, GridFill::Rows);
        // window 2 closed out of [1,2] [3,4] [5]
        let current = vec![vec![1], vec![3, 4], vec![5]];
        let target = grid.target(&grid.fill_order(&current, None));
        assert_eq!(target, vec![vec![1, 3], vec![4, 5]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn every_arrangement_converges_to_the_target() {
        // all ways to split 1..=n windows into columns, for both fills and a few shapes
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
        for fill in [GridFill::Rows, GridFill::Columns] {
            for (max_rows, max_columns) in [(1, 1), (2, 2), (2, 3), (3, 2), (4, 4)] {
                let grid = shape(max_rows, max_columns, fill);
                for permutation in &permutations {
                    for count in 1..=permutation.len() {
                        for current in splits(&permutation[..count]) {
                            for new_window in [None, Some(permutation[count - 1])] {
                                let target = grid.target(&grid.fill_order(&current, new_window));
                                let (arranged, _) = arrange_simulated(current.clone(), &target);
                                assert_eq!(arranged, target, "from {:?} with {:?}", current, grid);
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
        assert_eq!(grid.fill_order(&current, Some(5)), vec![1, 2, 3, 4, 5]);
        assert_eq!(
            grid.target(&grid.fill_order(&current, Some(5))),
            vec![vec![1, 4], vec![2, 5], vec![3]]
        );
    }

    #[test]
    fn closing_keeps_the_row_wise_order_from_before() {
        let grid = shape(2, 3, GridFill::Columns);
        let before = vec![vec![1, 4], vec![2, 5], vec![3, 6], vec![7]];
        // 2 closed; niri moved 5 up into its place
        let current = vec![vec![1, 4], vec![5], vec![3, 6], vec![7]];
        let order = arrange_order(&grid, &current, None, Some(&before));
        assert_eq!(order, vec![1, 3, 4, 5, 6, 7]);
        let target = grid.target(&order);
        assert_eq!(target, vec![vec![1, 5], vec![3, 6], vec![4, 7]]);
        assert_eq!(arrange_simulated(current, &target).0, target);
    }

    #[test]
    fn an_arranged_grid_needs_no_steps() {
        let grid = shape(2, 3, GridFill::Columns);
        let current = vec![vec![1, 4], vec![2], vec![3]];
        let target = grid.target(&grid.fill_order(&current, None));
        assert_eq!(arrange_simulated(current, &target).1, 0);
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
}
