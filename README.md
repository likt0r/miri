# miri (modal niri)

A [niri](https://github.com/niri-wm/niri) extension adding optional tiling layouts, such as **Master Stack**, similar to [hyprland](https://hypr.land/) or [mangowm](https://mangowm.github.io/)

https://github.com/user-attachments/assets/c31b51f0-7328-478a-9061-3b0b2978ae61

**Supported Layout Modes**
| Mode         | Status        |
| ------------ | ------------- |
| Master       | 🟡 In Progress (usable)|
| Grid         | 🟡 In Progress (usable)|
| Hybrid       | 📋 Planned     |
| Drag and Pan | 📋 Planned     |
| Dwindle      | ❌ Not Planned |

Also planned: a DMS bar plugin to display the current workspace layout mode
> [!WARNING]
> This project is in development. **There will be bugs**! Master layout is usable, but rough edges remain. Issues and PRs welcome!

## Installation
Run the install script from the latest release and follow the instructions
```sh
curl -fsSL https://github.com/MintyDoggo/miri/releases/latest/download/install.sh \
  -o /tmp/miri-install.sh \
  && sh /tmp/miri-install.sh \
  && rm /tmp/miri-install.sh
```
Once installed, the `miri` command will be available. Be sure `~/.local/bin` is in your `PATH`

Systemd is optional. To start miri, run `miri service start`. For automatic startup, add to your niri config:
```kdl
spawn-at-startup "miri" "service" "start"
```

> [!NOTE]
> The installer script also has an uninstall option, so feel free to try it out commitment free!

### Nix
The project also provides a flake, which can be imported as follows in the flake inputs:
```nix
  miri = {
    url = "github:MintyDoggo/miri";
    inputs.nixpkgs.follows = "nixpkgs"; # optional
    inputs.fenix.follows = "fenix"; # optional 
    inputs.flake-utils.follows = "flake-utils"; # optional
  };
```

The package can then be used and auto-started when niri launches, for example:
```nix
programs.niri = {
  settings = {
    spawn-at-startup = [
      { argv = [ (lib.getExe miri.packages.${system}.default) "service" "start"]; }
      ];
    };
};
```

## Keybinds setup
All miri actions can be spawned via `miri action <action-name>`. You can list all available actions by running `miri action`. To add an action to a keybind, edit your niri config and put the spawn command for the keybind you want
**Example:**
```js
Mod+S { spawn "miri" "action" "set-focused-workspace-mode" "scroll"; }
Mod+M { spawn "miri" "action" "set-focused-workspace-mode" "master"; }
Mod+G { spawn "miri" "action" "set-focused-workspace-mode" "grid"; }
Mod+C { spawn "miri" "action" "cycle-focused-workspace-mode"; }
```
## Current workspace mode
To query the mode of the focused workspace:
```sh
miri get focused-workspace-mode
```
For a status bar, `--watch` prints the current mode immediately and then a new line whenever it changes:
```sh
miri get focused-workspace-mode --watch
```

## Overrides setup
> [!IMPORTANT]
> Skip this section if you only use the miri CLI. Required if you're using the miri service

Checking the current list of overrides is the same as is for actions: `miri override` will display all of them

In your niri config (`~/.config/niri/config.kdl`), **add or replace** these keybinds with their equivalent miri override:
- `move-column-left`
- `move-column-right`
- `move-column-to-first`
- `move-column-to-last`
- `move-column-to-monitor-up`
- `move-column-to-monitor-down`
- `move-column-to-monitor-left`
- `move-column-to-monitor-right`
- `move-column-to-workspace-up`
- `move-column-to-workspace-down`
- `move-column-to-workspace`

**Example** of my niri configuration with miri overrides:
```js
Mod+Shift+Left { spawn "miri" "override" "move-column-left"; }                    // { move-column-left; }
Mod+Shift+Right { spawn "miri" "override" "move-column-right"; }                  // { move-column-right; }
Mod+Shift+Home { spawn "miri" "override" "move-column-to-first"; }                // { move-column-to-first; }
Mod+Shift+End { spawn "miri" "override" "move-column-to-last"; }                  // { move-column-to-last; }
Mod+Ctrl+Shift+WheelScrollUp { spawn "miri" "override" "move-column-left"; }      // { move-column-left; }
Mod+Ctrl+Shift+WheelScrollDown { spawn "miri" "override" "move-column-right"; }   // { move-column-right; }
Mod+Ctrl+WheelScrollLeft { spawn "miri" "override" "move-column-left"; }          // { move-column-left; }
Mod+Ctrl+WheelScrollRight { spawn "miri" "override" "move-column-right"; }        // { move-column-right; }
Mod+Shift+Ctrl+Up { spawn "miri" "override" "move-column-to-monitor-up"; }        // { move-column-to-monitor-up; }
Mod+Shift+Ctrl+Down { spawn "miri" "override" "move-column-to-monitor-down"; }    // { move-column-to-monitor-down; }
Mod+Shift+Ctrl+Left { spawn "miri" "override" "move-column-to-monitor-left"; }    // { move-column-to-monitor-left; }
Mod+Shift+Ctrl+Right { spawn "miri" "override" "move-column-to-monitor-right"; }  // { move-column-to-monitor-right; }
Mod+Shift+1 { spawn "miri" "override" "move-column-to-workspace" "1"; }           // { move-column-to-workspace 1; }
Mod+Shift+2 { spawn "miri" "override" "move-column-to-workspace" "2"; }           // { move-column-to-workspace 2; }
// ... etc                                                                        // { move-column-to-workspace <index>; }
Mod+Shift+W { spawn "miri" "override" "move-column-to-workspace" "web"; }         // { move-column-to-workspace "web"; }
Mod+Ctrl+I { spawn "miri" "override" "move-column-to-workspace-up"; }             // { move-column-to-workspace-up; }
Mod+Ctrl+U { spawn "miri" "override" "move-column-to-workspace-down"; }           // { move-column-to-workspace-down; }
Mod+Ctrl+WheelScrollDown cooldown-ms=150 { spawn "miri" "override" "move-column-to-workspace-down"; } // { move-column-to-workspace-down; }
Mod+Ctrl+WheelScrollUp cooldown-ms=150 { spawn "miri" "override" "move-column-to-workspace-up"; }     // { move-column-to-workspace-up; }
```
> [!NOTE]
> In the case that the miri service is not running or something goes wrong, miri will fallback on executing the niri action normally. This ensures your config always works as expected as long as miri is installed

Current version supported is `v26.04`. Will likely work on `niri-git` but it is currently untested

You're now all setup! Continue reading for further configuration

## Configuration
Miri can be configured though `~/.config/miri/config.toml`. After editing `config.toml`, run `miri action reload-config` to apply it without restarting the service (workspace modes stay as they are; `default_workspace_mode` only affects workspaces created later). These options are not finalized and will likely change, but if you are interested, here is the current configuration list:

```toml
[global]
# Default mode for new workspaces: "master", "grid" or "scroll"
default_workspace_mode = "master"
# Modes that cycle-focused-workspace-mode steps through, in order
mode_cycle = ["scroll", "master", "grid"]

# Settings for the master layout mode
[master]
# Width of the master column (0-100)
column_width_percentage = 50.0
# If true, single windows take full width
maximize_single_window = true

# Settings for the grid layout mode
[grid]
# Windows per column before a new column is started
max_rows = 2
# Columns that share the screen width; windows beyond max_rows * max_columns go into
# extra columns of the same width that scroll off screen
max_columns = 3
# "columns" (default): fill the first row left to right, then the next row (1 4 | 2 5 | 3 6)
# "snake": like "columns", but every row after the first runs back right to left (1 6 | 2 5 | 3 4)
# "rows": fill a column top to bottom, then start the next (1 2 | 3 4 | 5 6)
fill = "columns"
# "left-to-right": the first window is on the left; "right-to-left": on the right, columns are added to the left
direction = "left-to-right"
# Where a window that joins the grid goes: "last" (next free slot), "first" (every other window moves one slot on)
# or "after-focused" (right after the window that had focus)
new_window = "last"
# When a newly opened window does not fit: "add-column" (scroll further columns in), "add-row"
# (the grid grows a further row so every window stays on screen and just gets shorter) or
# "next-workspace" (the window moves to the next workspace on the same monitor that has room,
# focus follows it)
when_full = "add-column"
# Same choice for windows moved onto a full grid; defaults to "add-column" so manual moves do not
# spring away to another workspace unless asked to
when_full_on_move = "add-column"

# Per monitor overrides (every grid setting above), keyed by output name as `niri msg outputs` shows it
[grid.outputs.eDP-1]
max_columns = 2

# Settings for the scroll layout mode
[scroll]
# If true, focus stays on the current window when new windows open
maintain_focus_on_new_window = false
# If true, switching to scroll mode puts every tiled window in its own column
spread_windows_on_enter = false
# Width assigned to every column when spreading windows on entry (0-100)
column_width_percentage = 50.0
```

## Misc
ASCII art for installer
```
╔═══════-□×╗╔═════-□×╗    ╔══════-□×╗╔══════-□×╗
║          ║╚════════╝    ║>_ miri  ║║>_       ║
║          ║╔═════-□×╗    ╚═════════╝╚═════════╝
║          ║╚════════╝    ╔══════-□×╗╔══════-□×╗
║>_ miri   ║╔═════-□×╗    ║>_       ║║>_       ║
╚══════════╝╚════════╝    ╚═════════╝╚═════════╝
```
