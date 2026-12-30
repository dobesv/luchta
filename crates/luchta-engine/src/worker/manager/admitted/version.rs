//! Subtask protocol version negotiation between the `run` offer and the
//! frames a worker answers with.

/// First version with `runHeld`, `runReady` and `resumeRun`.
const HELD_RUNS_VERSION: u32 = 2;

/// Check that the `run` frame offered a version with held runs. The hold
/// frames carry no version of their own, so the offer alone decides.
pub(super) fn check_hold_version(offered: Option<u32>, frame: &str) -> Result<(), String> {
    match offered {
        None => Err(format!("{frame} received but subtasks were not offered")),
        Some(offered) if offered < HELD_RUNS_VERSION => Err(format!(
            "{frame} needs subtask protocol version {HELD_RUNS_VERSION}; offered 1..={offered}"
        )),
        Some(_) => Ok(()),
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_frames_need_a_version_two_offer() {
        assert_eq!(check_hold_version(Some(2), "runHeld"), Ok(()));
        assert_eq!(check_hold_version(Some(3), "runHeld"), Ok(()));
        assert_eq!(
            check_hold_version(Some(1), "runHeld"),
            Err("runHeld needs subtask protocol version 2; offered 1..=1".to_owned())
        );
        assert_eq!(
            check_hold_version(None, "runReady"),
            Err("runReady received but subtasks were not offered".to_owned())
        );
    }

    #[test]
    fn spawn_version_may_be_anything_up_to_the_offer() {
        assert_eq!(check_spawn_version(Some(2), Some(1)), Ok(()));
        assert_eq!(check_spawn_version(Some(2), Some(2)), Ok(()));
        assert!(check_spawn_version(Some(1), Some(2)).is_err());
    }
}
