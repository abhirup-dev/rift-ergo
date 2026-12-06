use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;

use rift_client::{
    ContainerTreeNode, Direction, LayoutCommand, LayoutKind, LayoutStateData, RiftCommand,
    WindowData, WindowId,
};
use serde::Deserialize;

use crate::rift::Rift;
use crate::{Result, focus_lease, logging};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    workspace: String,
    app_id: String,
    main_title_contains: String,
    window_title_contains: String,
}

impl Rule {
    fn matches(&self, w: &WindowData, title: &str) -> bool {
        !w.is_floating && w.bundle_id.as_deref() == Some(&self.app_id) && w.title.contains(title)
    }
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    workspace_name: String,
    space_id: u64,
    windows: BTreeSet<WindowId>,
}

/// An opt-in companion to native app_rules. It never routes a window to another
/// workspace or changes focus, and only handles a newly seen window once.
pub(crate) fn default_path() -> Result<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(|home| std::path::PathBuf::from(home).join(".config/rift/side-stack/default.json"))
        .ok_or_else(|| "missing HOME for side-stack rule".into())
}

pub(super) fn pending_repair(
    rift: &Rift,
    path: &Path,
    only_workspace: Option<&str>,
) -> Result<Option<(String, String)>> {
    if !path.try_exists()? || path.with_extension("disabled").try_exists()? {
        return Ok(None);
    }
    let rule = load_rule(path)?;
    if only_workspace.is_some_and(|name| rule.workspace != name) {
        return Ok(None);
    }
    let displays = rift.displays()?;
    let owners = rift.workspace_on_each_display(&rule.workspace, &displays)?;
    let [(display, workspace)] = owners.as_slice() else {
        return Ok(None);
    };
    let Some(space) = display.space else {
        return Ok(None);
    };
    let mut mains = workspace
        .windows
        .iter()
        .filter(|w| rule.matches(w, &rule.main_title_contains));
    let Some(main) = mains.next().filter(|_| mains.next().is_none()) else {
        return Ok(None);
    };
    let layout = rift.layout_state(space, workspace.index)?;
    let popups = popup_ids(&rule, &workspace.windows, main.id);
    Ok(repair_topology(&layout, main.id, &popups).map(|_| (display.uuid.clone(), rule.workspace)))
}

fn load_rule(path: &Path) -> Result<Rule> {
    let rule: Rule = serde_json::from_slice(&fs::read(path)?)?;
    if [
        &rule.workspace,
        &rule.app_id,
        &rule.main_title_contains,
        &rule.window_title_contains,
    ]
    .into_iter()
    .any(|s| s.trim().is_empty())
    {
        return Err("side-stack rule fields must be nonempty".into());
    }
    Ok(rule)
}

pub fn side_stack(path: &Path, input: &str) -> Result<()> {
    let rule = load_rule(path)?;
    let state = path.with_extension("seen.json");
    let disabled = path.with_extension("disabled");
    if input == "--status" {
        println!(
            "{}",
            if disabled.try_exists()? {
                "off"
            } else if state.try_exists()? {
                "on"
            } else {
                "not initialized"
            }
        );
        return Ok(());
    }
    if input == "--off" {
        fs::write(disabled, b"")?;
        return Ok(());
    }
    let event = if matches!(input, "--init" | "--on" | "--arrange") {
        None
    } else {
        let event: Event = serde_json::from_str(input)?;
        if event.kind != "windows_changed"
            || event.workspace_name != rule.workspace
            || disabled.try_exists()?
        {
            return Ok(());
        }
        Some(event)
    };
    let Some(_lock) = focus_lease::try_single_flight_at(path.with_extension("lock")) else {
        return if event.is_some() {
            Ok(())
        } else {
            Err("side-stack is busy; try again".into())
        };
    };
    if event.is_some() && disabled.try_exists()? {
        return Ok(());
    }
    let rift = Rift::connect()?;
    if input == "--arrange" {
        if disabled.try_exists()? {
            return Err("side-stack is off; enable it before arranging".into());
        }
        return arrange_existing(&rift, &rule, &disabled, None);
    }
    let Some(event) = event else {
        let mut workspaces = Vec::new();
        for display in rift.displays()? {
            if let Some(space) = display.space {
                workspaces.extend(
                    rift.workspaces(space)?
                        .into_iter()
                        .filter(|w| w.name == rule.workspace),
                );
            }
        }
        let [workspace] = workspaces.as_slice() else {
            return Err("side-stack baseline requires one visible workspace owner".into());
        };
        save_seen(&state, &workspace.windows.iter().map(|w| w.id).collect())?;
        if input == "--on" {
            match fs::remove_file(&disabled) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            if workspace.is_focused {
                return arrange_existing(&rift, &rule, &disabled, None);
            }
        }
        return Ok(());
    };
    // If no baseline exists (or it is unreadable), fail closed rather than
    // reinterpret all existing windows as new. Init must be run explicitly.
    let mut seen: BTreeSet<WindowId> = serde_json::from_slice(&fs::read(&state)?)?;
    let fresh: Vec<_> = event.windows.difference(&seen).copied().collect();
    let [window] = fresh.as_slice() else {
        if !fresh.is_empty() {
            seen.extend(fresh);
            save_seen(&state, &seen)?;
        }
        return Ok(());
    };
    seen.insert(*window);
    save_seen(&state, &seen)?;

    // Membership can be published before native focus and window title settle.
    // Never activate a workspace or focus a window on behalf of this rule.
    for attempt in 0..9 {
        if attempt != 0 {
            thread::sleep(Duration::from_millis(50));
        }
        if !rift
            .displays()?
            .iter()
            .any(|d| d.is_active_context && d.is_active_space && d.space == Some(event.space_id))
        {
            return Ok(());
        }
        let workspaces = rift.workspaces(event.space_id)?;
        let Some(ws) = workspaces
            .iter()
            .find(|w| w.name == rule.workspace && w.is_active && w.is_focused)
        else {
            return Ok(());
        };
        let Some(popup) = ws.windows.iter().find(|w| w.id == *window) else {
            continue;
        };
        if popup.is_floating
            || popup.bundle_id.as_deref() != Some(&rule.app_id)
            || rule.matches(popup, &rule.main_title_contains)
        {
            return Ok(());
        }
        if !rule.matches(popup, &rule.window_title_contains) {
            continue;
        }
        let mut mains = ws
            .windows
            .iter()
            .filter(|w| rule.matches(w, &rule.main_title_contains));
        let Some(main) = mains.next().filter(|_| mains.next().is_none()) else {
            return Ok(());
        };
        let layout = rift.layout_state(event.space_id, ws.index)?;
        if can_rebuild(
            &layout,
            main.id,
            *window,
            &popup_ids(&rule, &ws.windows, main.id),
        ) {
            return arrange_existing(&rift, &rule, &disabled, Some(*window));
        }
        let Some(stack) = adjacent_stack(&layout, main.id, *window) else {
            continue;
        };
        // Require that every existing tab belongs to the same app. Do not move
        // into nested or mixed-app stacks in this first version.
        if !stack.children.iter().all(|leaf| {
            leaf.window_id.is_some_and(|id| {
                ws.windows
                    .iter()
                    .any(|w| w.id == id && w.bundle_id.as_deref() == Some(&rule.app_id))
            })
        }) {
            return Ok(());
        }
        let stack_id = stack.node_id;
        if disabled.try_exists()? {
            return Ok(());
        }
        rift.execute(RiftCommand::Layout(LayoutCommand::MoveNode(
            Direction::Right,
        )))?;
        let after = rift.layout_state(event.space_id, ws.index)?;
        if in_stack(&after, main.id, *window, stack_id) {
            logging::info(&format!(
                "side-stack: placed {window:?} in workspace {}",
                rule.workspace
            ));
        } else {
            logging::warn("side-stack: move did not verify; no retry");
        }
        return Ok(());
    }
    logging::trace("side-stack: new window did not become the selected tile beside its stack");
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Repair {
    Join(WindowId, WindowId),
    Move(WindowId, u64),
}

/// Repair only a flat row of recognized windows, with at most one existing
/// rightmost stack. Make each native edit separately and verify its postcondition.
fn arrange_existing(
    rift: &Rift,
    rule: &Rule,
    disabled: &Path,
    only: Option<WindowId>,
) -> Result<()> {
    let active_space = || -> Result<u64> {
        rift.displays()?
            .into_iter()
            .find(|d| d.is_active_context && d.is_active_space)
            .and_then(|d| d.space)
            .ok_or_else(|| "side-stack requires a managed Desktop".into())
    };
    let space = active_space()?;
    let workspaces = rift.workspaces(space)?;
    let ws = workspaces
        .iter()
        .find(|w| w.name == rule.workspace && w.is_focused && w.is_active)
        .ok_or("focus the rule's workspace before arranging")?;
    let mut mains = ws
        .windows
        .iter()
        .filter(|w| rule.matches(w, &rule.main_title_contains));
    let main = mains
        .next()
        .filter(|_| mains.next().is_none())
        .ok_or("side-stack needs exactly one matching main window")?;
    let (main, index) = (main.id, ws.index);
    let popups = popup_ids(rule, &ws.windows, main);
    let layout = || rift.layout_state(space, index);
    let original = layout()?.focused_window;
    let mut last = None;
    let mut moved = 0;
    for _ in 0..8 {
        if active_space()? != space {
            break;
        }
        let before = layout()?;
        if let Some(source) = only
            && !can_rebuild(&before, main, source, &popups)
        {
            break;
        }
        let Some(plan) = repair_plan(&before, main, &popups) else {
            break;
        };
        let source = match plan {
            Repair::Join(source, _) | Repair::Move(source, _) => source,
        };
        let window = ws
            .windows
            .iter()
            .find(|w| w.id == source)
            .ok_or("side-stack candidate disappeared")?;
        if before.focused_window != Some(source) || before.selected_window != Some(source) {
            if only.is_some() {
                break;
            }
            rift.execute(rift.focus_window_command(window))?;
        }
        let mut ready = false;
        for _ in 0..8 {
            let current = layout()?;
            if repair_plan(&current, main, &popups) != Some(plan) {
                break;
            }
            if current.selected_window == Some(source) && current.focused_window == Some(source) {
                ready = active_space()? == space;
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        if !ready || disabled.try_exists()? {
            break;
        }
        let previous_count = before.container_tree.children.len();
        match plan {
            Repair::Join(_, target) => {
                rift.execute(RiftCommand::Layout(LayoutCommand::JoinWindow(
                    Direction::Right,
                )))?;
                let joined = layout()?;
                let Some(group) = joined.container_tree.children.last() else {
                    break;
                };
                if !joined.is_active_workspace
                    || active_space()? != space
                    || disabled.try_exists()?
                    || joined.selected_window != Some(source)
                    || joined.focused_window != Some(source)
                    || joined.container_tree.children.len() != previous_count - 1
                    || joined.container_tree.children[0].window_id != Some(main)
                    || group.layout_kind != Some(LayoutKind::Horizontal)
                    || group.children.len() != 2
                    || ![source, target].iter().all(|id| {
                        group
                            .children
                            .iter()
                            .any(|leaf| leaf.window_id == Some(*id))
                    })
                {
                    break;
                }
                rift.execute(RiftCommand::Layout(LayoutCommand::ToggleStack))?;
            }
            Repair::Move(_, _) => rift.execute(RiftCommand::Layout(LayoutCommand::MoveNode(
                Direction::Right,
            )))?,
        }
        let after = layout()?;
        let Some(right) = after.container_tree.children.last() else {
            break;
        };
        if after.container_tree.children.len() != previous_count - 1
            || after.container_tree.children[0].window_id != Some(main)
            || !is_stack(right)
            || !right.children.iter().any(|w| w.window_id == Some(source))
            || matches!(plan, Repair::Move(_, stack_id) if right.node_id != stack_id)
        {
            break;
        }
        last = Some(source);
        moved += 1;
        if only.is_some() {
            logging::info(&format!(
                "side-stack: rebuilt workspace {} stack for {source:?}",
                rule.workspace
            ));
            return Ok(());
        }
    }
    if let Some(original) = original
        && Some(original) != last
        && last.is_some()
        && active_space()? == space
        && layout()?.focused_window == last
        && let Some(window) = ws.windows.iter().find(|w| w.id == original)
    {
        rift.execute(rift.focus_window_command(window))?;
    }
    println!("side-stack: {moved} verified layout edits; ambiguous windows left alone");
    Ok(())
}

fn popup_ids(rule: &Rule, windows: &[WindowData], main: WindowId) -> BTreeSet<WindowId> {
    windows
        .iter()
        .filter(|w| w.id != main && rule.matches(w, &rule.window_title_contains))
        .map(|w| w.id)
        .collect()
}

fn can_rebuild(
    layout: &LayoutStateData,
    main: WindowId,
    source: WindowId,
    popups: &BTreeSet<WindowId>,
) -> bool {
    layout.container_tree.children.len() == 3
        && layout.selected_window == Some(source)
        && layout.focused_window == Some(source)
        && matches!(repair_plan(layout, main, popups), Some(Repair::Join(id, _)) if id == source)
}

fn repair_plan(
    layout: &LayoutStateData,
    main: WindowId,
    popups: &BTreeSet<WindowId>,
) -> Option<Repair> {
    if !layout.is_active_workspace {
        return None;
    }
    repair_topology(layout, main, popups)
}

fn repair_topology(
    layout: &LayoutStateData,
    main: WindowId,
    popups: &BTreeSet<WindowId>,
) -> Option<Repair> {
    let root = &layout.container_tree;
    let [left, middle @ .., right] = root.children.as_slice() else {
        return None;
    };
    if layout.mode != "traditional"
        || root.layout_kind != Some(LayoutKind::Horizontal)
        || left.window_id != Some(main)
        || middle.is_empty()
        || root
            .children
            .iter()
            .any(|w| w.is_fullscreen || w.is_fullscreen_within_gaps)
        || !middle
            .iter()
            .all(|w| w.window_id.is_some_and(|id| popups.contains(&id)))
    {
        return None;
    }
    let source = middle.last()?.window_id?;
    if is_stack(right)
        && !right.children.is_empty()
        && right
            .children
            .iter()
            .all(|w| w.window_id.is_some_and(|id| popups.contains(&id)))
    {
        Some(Repair::Move(source, right.node_id))
    } else {
        let target = right.window_id.filter(|id| popups.contains(id))?;
        Some(Repair::Join(source, target))
    }
}

fn is_stack(node: &ContainerTreeNode) -> bool {
    matches!(
        node.layout_kind,
        Some(LayoutKind::VerticalStack | LayoutKind::HorizontalStack)
    )
}

fn save_seen(path: &Path, seen: &BTreeSet<WindowId>) -> Result<()> {
    let temp = path.with_extension("tmp");
    fs::write(&temp, serde_json::to_vec(seen)?)?;
    fs::rename(temp, path)?;
    Ok(())
}

fn adjacent_stack(
    layout: &LayoutStateData,
    main: WindowId,
    popup: WindowId,
) -> Option<&ContainerTreeNode> {
    let [left, middle, right] = layout.container_tree.children.as_slice() else {
        return None;
    };
    (layout.is_active_workspace
        && layout.mode == "traditional"
        && layout.container_tree.layout_kind == Some(LayoutKind::Horizontal)
        && layout.selected_window == Some(popup)
        && layout.focused_window == Some(popup)
        && left.window_id == Some(main)
        && middle.window_id == Some(popup)
        && is_stack(right)
        && !right.children.is_empty()
        && ![left, middle, right]
            .iter()
            .any(|n| n.is_fullscreen || n.is_fullscreen_within_gaps))
    .then_some(right)
}

fn in_stack(layout: &LayoutStateData, main: WindowId, popup: WindowId, stack_id: u64) -> bool {
    let [left, right] = layout.container_tree.children.as_slice() else {
        return false;
    };
    left.window_id == Some(main)
        && right.node_id == stack_id
        && is_stack(right)
        && right.children.iter().any(|n| n.window_id == Some(popup))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(idx: u32) -> WindowId {
        WindowId { pid: 1, idx }
    }

    fn leaf(idx: u32) -> ContainerTreeNode {
        ContainerTreeNode {
            window_id: Some(id(idx)),
            ..Default::default()
        }
    }

    fn fixture() -> LayoutStateData {
        LayoutStateData {
            space_id: 1,
            workspace_id: 4,
            is_active_workspace: true,
            mode: "traditional".into(),
            floating_windows: vec![],
            tiled_windows: vec![id(1), id(2), id(3)],
            selected_window: Some(id(2)),
            focused_window: Some(id(2)),
            container_tree: ContainerTreeNode {
                layout_kind: Some(LayoutKind::Horizontal),
                children: vec![
                    leaf(1),
                    leaf(2),
                    ContainerTreeNode {
                        node_id: 10,
                        layout_kind: Some(LayoutKind::VerticalStack),
                        children: vec![leaf(3)],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        }
    }

    #[test]
    fn admits_only_the_selected_popup_immediately_left_of_the_stack() {
        let mut layout = fixture();
        assert_eq!(
            adjacent_stack(&layout, id(1), id(2)).map(|s| s.node_id),
            Some(10)
        );
        layout.focused_window = Some(id(1));
        assert!(adjacent_stack(&layout, id(1), id(2)).is_none());
        layout.focused_window = Some(id(2));
        layout.container_tree.children.swap(1, 2);
        assert!(adjacent_stack(&layout, id(1), id(2)).is_none());
    }

    #[test]
    fn rebuilds_collapsed_stack_only_for_the_new_already_focused_thread() {
        let mut layout = fixture();
        layout.container_tree.children[2] = leaf(3);
        let popups = BTreeSet::from([id(2), id(3)]);
        assert!(can_rebuild(&layout, id(1), id(2), &popups));
        assert!(!can_rebuild(&layout, id(1), id(3), &popups));
        assert!(!can_rebuild(
            &layout,
            id(1),
            id(2),
            &BTreeSet::from([id(2)])
        ));
        layout.focused_window = Some(id(1));
        assert!(!can_rebuild(&layout, id(1), id(2), &popups));
    }

    #[test]
    fn can_preflight_inactive_workspace_without_treating_it_as_safe_to_edit() {
        let mut layout = fixture();
        layout.is_active_workspace = false;
        let popups = BTreeSet::from([id(2), id(3)]);
        assert_eq!(
            repair_topology(&layout, id(1), &popups),
            Some(Repair::Move(id(2), 10))
        );
        assert_eq!(repair_plan(&layout, id(1), &popups), None);
    }

    #[test]
    fn repairs_only_the_rightmost_recognized_windows() {
        let mut layout = fixture();
        let popups = BTreeSet::from([id(2), id(3), id(4)]);
        assert_eq!(
            repair_plan(&layout, id(1), &popups),
            Some(Repair::Move(id(2), 10))
        );
        layout.container_tree.children[2] = leaf(3);
        assert_eq!(
            repair_plan(&layout, id(1), &popups),
            Some(Repair::Join(id(2), id(3)))
        );
        layout.container_tree.children.insert(2, leaf(4));
        assert_eq!(
            repair_plan(&layout, id(1), &popups),
            Some(Repair::Join(id(4), id(3)))
        );
        layout.container_tree.children[1] = leaf(5);
        assert_eq!(repair_plan(&layout, id(1), &popups), None);
    }

    #[test]
    fn verifies_membership_in_the_same_stack_without_moving_main() {
        let mut layout = fixture();
        assert!(!in_stack(&layout, id(1), id(2), 10));
        let popup = layout.container_tree.children.remove(1);
        layout.container_tree.children[1].children.push(popup);
        assert!(in_stack(&layout, id(1), id(2), 10));
        assert!(!in_stack(&layout, id(1), id(2), 11));
        layout.container_tree.children.swap(0, 1);
        assert!(!in_stack(&layout, id(1), id(2), 10));
    }
}
