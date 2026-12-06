//! Replay the workspace-routing part of the active Rift config for existing windows.
//! Admission effects (floating, resize, focus, manage) are not replayed.
use std::collections::BTreeMap;

use regex::{Regex, RegexBuilder};
use rift_client::{LayoutCommand, RiftCommand, WindowData, WorkspaceData, WorkspaceSelector};
use serde::Deserialize;

use crate::rift::Rift;
use crate::transaction::{EventExpectation, RiftTransaction};
use crate::{Result, focus_lease, logging, notify};

use super::{side_stack, switch_workspace::activate_on_display};

#[derive(Deserialize)]
struct ActiveConfig {
    virtual_workspaces: VirtualWorkspaces,
}

#[derive(Deserialize)]
struct VirtualWorkspaces {
    mode: String,
    #[serde(default)]
    app_rules: Vec<Rule>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Rule {
    app_id: Option<String>,
    app_name: Option<String>,
    title_substring: Option<String>,
    title_regex: Option<String>,
    ax_role: Option<String>,
    ax_subrole: Option<String>,
    window_tags: Option<u64>,
    size: Option<Dimensions>,
    workspace: Option<WorkspaceSelector>,
    manage: Option<bool>,
    floating: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Dimensions {
    w: Option<serde_json::Value>,
    h: Option<serde_json::Value>,
}

struct Matcher {
    rule: Rule,
    regex: Option<Regex>,
    hidden_matchers: usize,
}

impl Matcher {
    fn compile(mut rule: Rule) -> Option<Self> {
        let lower = |s: Option<String>| s.filter(|s| !s.is_empty()).map(|s| s.to_lowercase());
        rule.app_id = rule
            .app_id
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        rule.app_name = lower(rule.app_name);
        rule.title_substring = lower(rule.title_substring);
        if rule.window_tags == Some(0) {
            return None;
        }
        let regex = match rule.title_regex.as_deref().filter(|s| !s.is_empty()) {
            Some(pattern) => Some(
                RegexBuilder::new(pattern)
                    .case_insensitive(true)
                    .build()
                    .ok()?,
            ),
            None => None,
        };
        let hidden_matchers = [rule.ax_role.as_deref(), rule.ax_subrole.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .count()
            + usize::from(rule.window_tags.is_some())
            + rule.size.as_ref().map_or(0, |size| {
                [&size.w, &size.h]
                    .into_iter()
                    .flatten()
                    .filter(|v| v.is_string())
                    .count()
            });
        Some(Self {
            rule,
            regex,
            hidden_matchers,
        })
        .filter(|m| m.specificity() != 0)
    }

    fn specificity(&self) -> usize {
        self.hidden_matchers
            + [
                self.rule.app_id.is_some(),
                self.rule.app_name.is_some(),
                self.rule.title_substring.is_some(),
                self.regex.is_some(),
            ]
            .into_iter()
            .filter(|present| *present)
            .count()
    }

    fn could_match(&self, window: &WindowData) -> bool {
        self.rule.app_id.as_deref().is_none_or(|id| {
            window
                .bundle_id
                .as_deref()
                .is_some_and(|actual| actual.eq_ignore_ascii_case(id))
        }) && self.rule.app_name.as_deref().is_none_or(|name| {
            window.app_name.as_ref().is_some_and(|actual| {
                let actual = actual.to_lowercase();
                name.contains(&actual) || actual.contains(name)
            })
        }) && self
            .rule
            .title_substring
            .as_deref()
            .is_none_or(|title| window.title.to_lowercase().contains(title))
            && self
                .regex
                .as_ref()
                .is_none_or(|regex| regex.is_match(&window.title))
    }
}

fn home<'a>(rules: &'a [Matcher], window: &WindowData) -> Option<&'a WorkspaceSelector> {
    if window.is_floating || window.externally_managed {
        return None;
    }
    // Same precedence as Rift: specificity first, config order for ties. If a
    // potentially winning rule needs admission-only metadata, leave it alone.
    let (_, rule) = rules
        .iter()
        .enumerate()
        .filter(|(_, r)| r.could_match(window))
        .max_by_key(|(index, r)| (r.specificity(), std::cmp::Reverse(*index)))?;
    if rule.hidden_matchers != 0 || rule.rule.floating || rule.rule.manage == Some(false) {
        return None;
    }
    rule.rule.workspace.as_ref()
}

fn resolve<'a>(
    workspaces: &'a [WorkspaceData],
    selector: &WorkspaceSelector,
) -> Option<&'a WorkspaceData> {
    let mut matches = workspaces.iter().filter(|w| match selector {
        WorkspaceSelector::Index(index) => w.index == *index,
        WorkspaceSelector::Name(name) => w.name == *name,
    });
    matches
        .next()
        .filter(|w| w.display_uuid.is_some() && matches.next().is_none())
}

fn plan<'a>(
    workspaces: &'a [WorkspaceData],
    rules: &[Matcher],
) -> Vec<(&'a WorkspaceData, &'a WindowData, &'a WorkspaceData)> {
    let mut counts = BTreeMap::new();
    for window in workspaces.iter().flat_map(|w| &w.windows) {
        *counts.entry(window.id.idx).or_insert(0usize) += 1;
    }
    let counts = &counts;
    workspaces
        .iter()
        .flat_map(|source| {
            source.windows.iter().filter_map(move |window| {
                let target = resolve(workspaces, home(rules, window)?)?;
                (target.id != source.id
                    && source.display_uuid.is_some()
                    && counts[&window.id.idx] == 1)
                    .then_some((source, window, target))
            })
        })
        .collect()
}

/// Returns false on the older per-display model so callers can preserve the
/// explicitly configured legacy workflow.
pub(super) fn run(rift: &Rift, workspace: Option<&str>, dry_run: bool) -> Result<bool> {
    let cfg: ActiveConfig = serde_json::from_value(rift.config()?)?;
    if cfg.virtual_workspaces.mode != "global" {
        return Ok(false);
    }
    let rules: Vec<_> = cfg
        .virtual_workspaces
        .app_rules
        .into_iter()
        .filter_map(Matcher::compile)
        .collect();
    let _guard = if dry_run {
        None
    } else {
        Some(focus_lease::try_single_flight().ok_or("another workspace command is running")?)
    };
    let workspaces = rift.visible_workspaces()?;
    let moves: Vec<_> = plan(&workspaces, &rules)
        .into_iter()
        .filter(|(source, _, _)| workspace.is_none_or(|name| source.name == name))
        .collect();
    let stack_path = side_stack::default_path()?;
    if dry_run {
        for (source, window, target) in &moves {
            println!("{} {} -> {}", window.id.idx, source.name, target.name);
        }
        println!(
            "{} planned moves; side-stack: {}",
            moves.len(),
            if side_stack::pending_repair(rift, &stack_path, workspace)?.is_some() {
                "repairable now"
            } else {
                "no repairable layout now"
            }
        );
        return Ok(true);
    }
    let origin = rift.focused_workspace(&rift.displays()?)?;
    let mut moved = 0;
    let result = (|| -> Result<()> {
        if !moves.is_empty() {
            let tx = RiftTransaction::for_batch(rift, moves.len())?;
            for (source, window, target) in &moves {
                let current = rift.visible_workspaces()?;
                if !plan(&current, &rules).iter().any(|(s, w, t)| {
                    s.id == source.id
                        && w.id == window.id
                        && t.id == target.id
                        && t.display_uuid == target.display_uuid
                }) {
                    logging::info(&format!("rehome: skipped changed move for {:?}", window.id));
                    continue;
                }
                let owner = target.display_uuid.as_deref().expect("planned owner");
                tx.step(
                    "rehome window to its native workspace",
                    RiftCommand::Layout(LayoutCommand::MoveWindowToWorkspace {
                        workspace: WorkspaceSelector::Index(target.index),
                        follow: false,
                        window_id: Some(window.id.idx),
                    }),
                    EventExpectation::Workspace {
                        display_uuid: owner,
                        workspace_name: &target.name,
                    },
                    |rift| {
                        Ok(rift.visible_workspaces()?.iter().any(|w| {
                            w.id == target.id
                                && w.display_uuid.as_deref() == Some(owner)
                                && w.windows.iter().any(|w| w.id == window.id)
                        }))
                    },
                )?;
                moved += 1;
            }
        }
        if let Some((owner, name)) = side_stack::pending_repair(rift, &stack_path, workspace)? {
            let previous = rift
                .visible_workspaces()?
                .into_iter()
                .find(|w| w.is_active && w.display_uuid.as_deref() == Some(&owner));
            let repair = activate_on_display(rift, &name, &owner, rift.displays()?)
                .and_then(|_| side_stack(&stack_path, "--arrange"));
            let restore = previous
                .filter(|w| owner != origin.display_uuid && w.name != name)
                .map(|w| activate_on_display(rift, &w.name, &owner, rift.displays()?).map(|_| ()))
                .transpose();
            repair?;
            restore?;
        }
        Ok(())
    })();
    // Always try to restore the original context, including after partial failure.
    let restore = (|| -> Result<()> {
        activate_on_display(
            rift,
            &origin.workspace.name,
            &origin.display_uuid,
            rift.displays()?,
        )?;
        if let Some(window) = origin.focused_window
            && rift.visible_workspaces()?.iter().any(|w| {
                w.id == origin.workspace.id
                    && w.windows.iter().any(|w| w.id == window.id && !w.is_focused)
            })
        {
            rift.execute(rift.focus_window_command(&window))?;
        }
        Ok(())
    })();
    if let Err(error) = &restore {
        logging::info(&format!("rehome: focus restore failed: {error}"));
    }
    result?;
    restore?;
    notify::moved(format!(
        "rehome: {moved} of {} planned moves completed",
        moves.len()
    ));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_client::WindowId;
    use serde_json::json;

    fn window(idx: u32, title: &str) -> WindowData {
        WindowData {
            id: WindowId { pid: 1, idx },
            title: title.into(),
            frame: Default::default(),
            is_floating: false,
            externally_managed: false,
            is_focused: false,
            bundle_id: Some("com.test.slack".into()),
            app_name: Some("Slack".into()),
            window_server_id: Some(idx),
            layout_position: None,
        }
    }

    fn workspace(index: usize, name: &str, owner: &str, windows: Vec<WindowData>) -> WorkspaceData {
        WorkspaceData {
            id: index.to_string(),
            index,
            name: name.into(),
            layout_mode: "traditional".into(),
            is_active: false,
            display_uuid: Some(owner.into()),
            is_focused: false,
            window_count: windows.len(),
            windows,
        }
    }

    fn rules(rules: &serde_json::Value) -> Vec<Matcher> {
        let cfg: ActiveConfig = serde_json::from_value(
            json!({"virtual_workspaces":{"mode":"global","app_rules":rules}}),
        )
        .unwrap();
        cfg.virtual_workspaces
            .app_rules
            .into_iter()
            .filter_map(Matcher::compile)
            .collect()
    }

    #[test]
    fn plans_across_inactive_workspaces_and_preserves_current_owner() {
        let rules = rules(&json!([{"app_id":"COM.TEST.SLACK","workspace":"7","size":null}]));
        let mut ws = vec![
            workspace(0, "1", "builtin", vec![window(1, "first")]),
            workspace(1, "2", "external", vec![window(2, "second")]),
            workspace(4, "7", "external", vec![window(3, "already home")]),
        ];
        assert_eq!(
            plan(&ws, &rules)
                .iter()
                .map(|(s, w, t)| (s.name.as_str(), w.id.idx, t.display_uuid.as_deref()))
                .collect::<Vec<_>>(),
            vec![("1", 1, Some("external")), ("2", 2, Some("external"))]
        );
        ws[1].windows[0].id.idx = 1;
        assert!(plan(&ws, &rules).is_empty());
    }

    #[test]
    fn specific_exception_beats_fallback_and_missing_observations_fail_closed() {
        let rules = rules(&json!([
            {"app_name":"Slack","workspace":"7"},
            {"app_name":"Slack","workspace":"2"},
            {"app_name":"Slack","title_regex":"^settings","floating":true},
            {"app_id":"com.test.slack","title_substring":"dialog","ax_role":"AXWindow","workspace":1}
        ]));
        assert_eq!(
            home(&rules, &window(1, "Thread")),
            Some(&WorkspaceSelector::Name("7".into()))
        );
        assert_eq!(home(&rules, &window(2, "SETTINGS pane")), None);
        assert_eq!(home(&rules, &window(3, "Dialog")), None);
        let mut external = window(4, "Thread");
        external.externally_managed = true;
        assert_eq!(home(&rules, &external), None);
    }
}
