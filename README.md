# Rift Ergo

Rift Ergo adds a few workflows to the local macOS Rift setup. It uses the typed
Rift 0.8.9 client over Mach IPC. Rift's `app_rules` assign new windows to global
workspaces; `workspace_rules` express display preferences. Each global workspace
has one current owner. Manually moving a workspace changes that owner.

## Active shortcuts

| Shortcut | What it does |
| --- | --- |
| Option–workspace key | `switch-workspace` activates the workspace on its current owner. If a native fullscreen Space hides the owner, Ergo can recover the exact managed macOS Desktop first. |
| Option–Shift–workspace key | Rift's native move-and-follow sends the focused window to the selected workspace. |
| Option–Shift–Backquote | `move-window-to-display next` sends the focused window to the workspace active on the next display and follows it. |
| Option–Shift–Tab | `move-workspace-to-display next` moves the whole focused workspace to the next display using Rift's global ownership transfer. |
| Option–Shift–0 | `rehome` routes existing windows across visible managed workspaces, then repairs the enabled side stack and restores the starting workspace. |

The shortcut config sets `RIFT_ERGO_WORKSPACE_MODE=global` for workspace
switching and workspace display moves. Rehome reads the mode and app rules from
Rift's live config. The `focused_window_changed` hook covers focus changes that
Rift leaves in a hidden workspace; a short lease keeps it from interfering with
Ergo's own focus changes.

## Rehome existing windows

`rift-ergo rehome --dry-run` previews window moves and checks whether the side
stack can be repaired as it stands. Run `rift-ergo rehome` to apply the changes.
Either form accepts an optional workspace name to limit the source and layout
repair to that workspace.

Rehome moves matched tiled windows to their target workspaces without changing
display ownership, floating state, or window sizes. It leaves unmatched windows,
workspaces hidden by native fullscreen, and windows whose placement depends on
unavailable admission data (AX roles, window tags, initial size) alone. If the
originally focused window stays in its workspace, Ergo restores that focus too.

## Slack side stack

Slack Main stays on the left, with thread pop-ups in an overlapping stack on the
right. The rule only acts when it recognizes the main window and the affected
threads. If Rift collapsed the last thread to a plain tile, Ergo can rebuild the
stack from two matching threads. It leaves ambiguous layouts alone.

Example `~/.config/rift/side-stack/default.json` (case-sensitive title matches):

```json
{
  "workspace": "7",
  "app_id": "com.tinyspeck.slackmacgap",
  "main_title_contains": "[Main]",
  "window_title_contains": "(Thread)"
}
```

For automatic placement, seed the rule before subscribing to new-window events:

```sh
helper="$HOME/.config/rift/bin/rift-ergo"
rule="$HOME/.config/rift/side-stack/default.json"
"$helper" on-side-stack "$rule" --init
rift-cli subscribe cli --event windows_changed --command "$helper" \
  --args on-side-stack --args "$rule"
```

A runtime subscription must be registered again after a Rift restart unless
installed as a startup command. Manual rehome doesn't depend on that subscription.
Use `side-stack --status`, `--off`, or `--on` to control the rule. Use
`side-stack --arrange` to repair it directly while its workspace is focused.

## Build, install, and diagnose

```sh
make check
make install
```

The default install path is `~/.config/rift/bin/rift-ergo`. Override it with
`make install PREFIX=/another/path`. Installing does not change Rift's config.
Run `rift-ergo --log-path` to locate the workflow log. To verify a live startup,
use `rift-cli query displays` and `rift-cli query workspaces`, not just a version
check or a process listing.
