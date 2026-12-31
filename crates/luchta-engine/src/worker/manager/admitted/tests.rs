//! Engine tests for subtask admission. A python relay stands in for the
//! worker process: it pipes the worker's stdin/stdout to a Unix socket that the
//! test drives frame by frame, so every step is ordered by explicit messages
//! rather than sleeps. A trace recorder checks weight conservation after every
//! acquisition event.

mod budget;
mod failures;
mod harness;
mod held;
mod lifecycle;
mod pressure;
mod teardown;
mod trace;
