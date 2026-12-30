//! Wire fixtures for the subtask protocol frames. The JSON files under
//! `tests/fixtures/subtasks/` are the canonical encoding; the TypeScript SDK
//! mirrors them, so a change here is a protocol change.

use std::path::PathBuf;

use luchta_worker::{
    RunSubtask, SubtaskSpec, WorkerMessage, WorkerRequest, WorkerResponse, MAX_SUBTASK_GRANT,
    SUBTASK_PROTOCOL_VERSION,
};
use serde::de::DeserializeOwned;
use serde::Serialize;

fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/subtasks")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .trim_end()
        .to_owned()
}

/// Parses the fixture, checks it against `expected`, and checks that
/// serializing the value reproduces the fixture byte for byte.
fn assert_round_trip<T>(name: &str, expected: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let json = fixture(name);
    let parsed: T = serde_json::from_str(&json).expect("fixture parses");
    assert_eq!(&parsed, expected, "{name} decoded");
    assert_eq!(
        serde_json::to_string(&parsed).expect("serialize"),
        json,
        "{name} re-encoded"
    );
}

fn build_request() -> WorkerRequest {
    let mut request = WorkerRequest::new("pkg#build", "tsc -b");
    request.cwd = Some("/repo/pkg".to_owned());
    request
        .env
        .insert("NODE_ENV".to_owned(), "production".to_owned());
    request
}

#[test]
fn run_request_offering_subtasks_round_trips() {
    let request = build_request().with_subtasks(true);
    assert_eq!(request.subtasks, Some(SUBTASK_PROTOCOL_VERSION));
    assert_round_trip("run-request-offer-v2.json", &WorkerMessage::Run(request));
}

#[test]
fn version_one_offer_round_trips_and_stays_version_one() {
    let mut request = build_request();
    request.subtasks = Some(1);
    assert_eq!(request.subtask_version(), Some(1));
    assert_round_trip("run-request-offer.json", &WorkerMessage::Run(request));
}

#[test]
fn legacy_run_request_decodes_without_subtasks_and_re_encodes_unchanged() {
    let message: WorkerMessage =
        serde_json::from_str(&fixture("run-request-legacy.json")).expect("legacy request parses");
    let WorkerMessage::Run(request) = &message else {
        panic!("expected a run message, got {message:?}");
    };
    assert_eq!(
        request.subtasks, None,
        "legacy requests must not offer subtasks"
    );
    assert_round_trip(
        "run-request-legacy.json",
        &WorkerMessage::Run(build_request()),
    );
}

#[test]
fn run_request_without_offer_omits_the_subtasks_field() {
    let encoded = serde_json::to_string(&WorkerMessage::Run(build_request().with_subtasks(false)))
        .expect("serialize");
    assert_eq!(encoded, fixture("run-request-legacy.json"));
    assert!(!encoded.contains("subtasks"), "{encoded}");
}

#[test]
fn spawn_subtasks_round_trips() {
    let response = WorkerResponse::spawn_subtasks_at(
        "pkg#build",
        1,
        [
            SubtaskSpec::new("project-a", 1),
            SubtaskSpec::new("project-b", 3),
        ],
    );
    assert_round_trip("spawn-subtasks.json", &response);
}

#[test]
fn run_subtask_round_trips() {
    let message = WorkerMessage::RunSubtask(RunSubtask::new("pkg#build", "project-b", 3, 42));
    assert_round_trip("run-subtask.json", &message);
}

#[test]
fn run_subtask_with_largest_grant_round_trips() {
    let message = WorkerMessage::RunSubtask(RunSubtask::new(
        "pkg#build",
        "project-b",
        3,
        MAX_SUBTASK_GRANT,
    ));
    assert_round_trip("run-subtask-max-grant.json", &message);
}

#[test]
fn subtask_done_round_trips() {
    let grant = RunSubtask::new("pkg#build", "project-b", 3, 42);
    assert_round_trip("subtask-done.json", &WorkerResponse::subtask_done(&grant));
}

#[test]
fn held_run_frames_round_trip() {
    assert_round_trip("run-held.json", &WorkerResponse::run_held("pkg#build"));
    assert_round_trip("run-ready.json", &WorkerResponse::run_ready("pkg#build"));
    assert_round_trip(
        "resume-run.json",
        &WorkerMessage::ResumeRun {
            id: "pkg#build".to_owned(),
        },
    );
}

#[test]
fn spawn_subtasks_without_version_round_trips_without_one() {
    // Wrappers forward what the worker sent; the engine rejects it.
    let response = WorkerResponse::SpawnSubtasks {
        id: "pkg#build".to_owned(),
        version: None,
        subtasks: vec![SubtaskSpec::new("project-a", 1)],
    };
    assert_round_trip("spawn-subtasks-no-version.json", &response);
}

#[test]
fn spawn_subtasks_with_null_version_decodes_as_missing() {
    let json = r#"{"type":"spawnSubtasks","id":"pkg#build","version":null,"subtasks":[{"key":"project-a","weight":1}]}"#;
    let response: WorkerResponse = serde_json::from_str(json).expect("null version parses");
    assert!(
        matches!(
            response,
            WorkerResponse::SpawnSubtasks { version: None, .. }
        ),
        "{response:?}"
    );
    assert_eq!(
        serde_json::to_string(&response).expect("serialize"),
        fixture("spawn-subtasks-no-version.json")
    );
}

#[test]
fn spawn_subtasks_with_non_integer_version_is_malformed() {
    let json = r#"{"type":"spawnSubtasks","id":"pkg#build","version":"1","subtasks":[]}"#;
    assert!(serde_json::from_str::<WorkerResponse>(json).is_err());
}

#[test]
fn subtask_done_without_grant_is_malformed() {
    let json = r#"{"type":"subtaskDone","id":"pkg#build","key":"project-b"}"#;
    assert!(serde_json::from_str::<WorkerResponse>(json).is_err());
}
