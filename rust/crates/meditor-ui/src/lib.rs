//! `meditor-ui` — thin check, annotation, proposal review, and fine-adjust UI
//! connected to `meditord` over local IPC (DESIGN.md §4).

#![forbid(unsafe_code)]

pub mod client;
pub mod controller;
pub mod frame;
pub mod model;
