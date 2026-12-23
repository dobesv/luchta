//! Subtask protocol version negotiation between the `run` offer and a
//! worker's `spawnSubtasks`.

/// Check a `spawnSubtasks` version against what the `run` frame offered.
pub(super) fn check_spawn_version(
    offered: Option<u32>,
    version: Option<u32>,
) -> Result<(), String> {
    let Some(offered) = offered else {
        return Err("spawnSubtasks received but subtasks were not offered".to_owned());
    };
    match version {
        None => Err("spawnSubtasks has no subtask protocol version".to_owned()),
        Some(version) if (1..=offered).contains(&version) => Ok(()),
        Some(version) => Err(format!(
            "spawnSubtasks uses subtask protocol version {version}; offered 1..={offered}"
        )),
    }
}
