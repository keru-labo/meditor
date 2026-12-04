//! Executes the shared `rust/tests/mcp_bdd.rs` Gherkin runner from `meditor-mcp`
//! so Phase 1 BDD scenarios can be verified without linking the legacy GUI crate.

#[path = "../../../tests/mcp_bdd.rs"]
mod shared_mcp_bdd;
