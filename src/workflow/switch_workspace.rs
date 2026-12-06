use rift_client::DisplayData;

use crate::Result;
use crate::policy;
use crate::rift::Rift;
use crate::space_escape;
use crate::transaction::RiftTransaction;

use super::placement;

/// Show `workspace_name` where its windows are, replacing
/// scripts/switch-workspace-smart.
///
/// Every display that holds windows of the workspace switches to it: both
/// when the workspace is spread across both, one when it lives on one. Only a
/// workspace with no windows anywhere falls back to the display the monitor
/// profile assigns it, so an empty workspace still opens somewhere sensible.
///
/// Displays are switched with the one the keyboard is on last, so focus ends
/// there when it is among them; otherwise focus follows to the display that
/// was switched. Each per-display step shares the transaction's
/// event-confirmed waits and the unmanaged-space recovery in `space_escape`.
pub fn switch_workspace(workspace_name: &str) -> Result<()> {
    let rift = Rift::connect()?;
    let mut displays = rift.displays()?;
    if std::env::var("RIFT_ERGO_WORKSPACE_MODE").as_deref() == Ok("global") {
        let (uuid, displays) = discover_global_owner(
            workspace_name,
            displays,
            |displays| {
                Ok(rift
                    .workspace_on_each_display(workspace_name, displays)?
                    .into_iter()
                    .map(|(display, _)| display.uuid)
                    .collect())
            },
            |displays| {
                let origin = space_escape::active_display_uuid(displays);
                let mut candidates: Vec<_> = displays
                    .iter()
                    .filter(|display| space_escape::can_recover_fullscreen(display))
                    .map(|display| display.uuid.clone())
                    .collect();
                candidates.sort_by_key(|uuid| Some(uuid) != origin.as_ref());
                candidates
            },
            |uuid, displays| space_escape::ensure_managed_space(&rift, uuid, displays),
        )?;
        activate_on_display(&rift, workspace_name, &uuid, displays)?;
        return Ok(());
    }
    let origin = space_escape::active_display_uuid(&displays);

    let mut targets: Vec<String> = rift
        .workspace_on_each_display(workspace_name, &displays)?
        .into_iter()
        .filter(|(_, workspace)| !workspace.windows.is_empty())
        .map(|(display, _)| display.uuid)
        .collect();
    if targets.is_empty() {
        targets.push(policy::target_display(workspace_name, &displays)?);
    }
    if let Some(origin) = &origin
        && let Some(position) = targets.iter().position(|uuid| uuid == origin)
    {
        let origin = targets.remove(position);
        targets.push(origin);
    }

    for uuid in &targets {
        displays = activate_on_display(&rift, workspace_name, uuid, displays)?;
    }
    crate::notify::switched(format!(
        "workspace {workspace_name} on {} display{}",
        targets.len(),
        if targets.len() == 1 { "" } else { "s" }
    ));
    Ok(())
}

/// Global queries exclude workspaces on inactive native Spaces, even when
/// explicitly queried by Space ID. Recover only if no owner is visible, and
/// ask Rift again after each recovery: it may change workspace ownership.
fn discover_global_owner<S>(
    name: &str,
    mut state: S,
    mut owners: impl FnMut(&S) -> Result<Vec<String>>,
    candidates: impl FnOnce(&S) -> Vec<String>,
    mut recover: impl FnMut(&str, S) -> Result<S>,
) -> Result<(String, S)> {
    let mut found = owners(&state)?;
    if found.is_empty() {
        for uuid in candidates(&state) {
            state = recover(&uuid, state)?;
            found = owners(&state)?;
            if !found.is_empty() {
                break;
            }
        }
    }
    match found.len() {
        1 => Ok((found.remove(0), state)),
        count => Err(crate::state_error(format!(
            "expected one owner for global workspace {name}, found {count}"
        ))),
    }
}

/// Make `workspace_name` the active workspace on `display_uuid`, acquiring that
/// display first, and return refreshed display data.
///
/// Refreshed rather than reused because getting here can leave a fullscreen
/// space and always moves focus, both of which invalidate `displays`.
pub(super) fn activate_on_display(
    rift: &Rift,
    workspace_name: &str,
    display_uuid: &str,
    displays: Vec<DisplayData>,
) -> Result<Vec<DisplayData>> {
    let displays = space_escape::ensure_managed_space(rift, display_uuid, displays)?;
    let target = rift.target_context(workspace_name, display_uuid.to_owned(), &displays)?;

    // Rift's auto-back-and-forth is disabled in config, but re-issuing a switch
    // that is already satisfied can still shift context, so do nothing instead.
    if target.display_is_active && target.workspace_is_active {
        return Ok(displays);
    }

    let transaction = RiftTransaction::new(rift)?;
    placement::prepare_target(rift, &transaction, &target, workspace_name)?;
    rift.displays()
}

#[cfg(test)]
mod tests {
    use super::discover_global_owner;

    #[test]
    fn recovers_hidden_desktop_then_uses_refreshed_workspace_owner() {
        let (owner, recovered) = discover_global_owner(
            "2",
            false,
            |recovered| {
                Ok(if *recovered {
                    vec!["external".into()]
                } else {
                    vec![]
                })
            },
            |_| vec!["external".into(), "builtin".into()],
            |uuid, _| {
                assert_eq!(uuid, "external");
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(owner, "external");
        assert!(recovered);
    }

    #[test]
    fn visible_owner_or_ambiguous_ownership_never_probes_other_desktops() {
        for owners in [
            vec!["external".into()],
            vec!["external".into(), "builtin".into()],
        ] {
            let result = discover_global_owner(
                "2",
                (),
                |_| Ok(owners.clone()),
                |_| panic!("only a missing owner should probe desktops"),
                |_, _| unreachable!(),
            );
            assert_eq!(result.is_ok(), owners.len() == 1);
        }
    }
}
