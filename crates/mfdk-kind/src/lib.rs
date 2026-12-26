//! The kind runner: a kind cluster per checkout, the function's chart
//! installed with Helm from synthesised chart values, and the handle read
//! by comparing the ready pods of each StatefulSet with its `ready-min`.

pub mod cases;
pub mod cluster;
pub mod release;
pub mod report;
pub mod selection;
