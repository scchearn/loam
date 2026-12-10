//! Hub sync foundations: the source config (`hub.sources` in `config.json`),
//! the clone root, and the machine-local sync registry and lock under
//! `<configRoot>/hubs/`. Nothing here writes into a clone's working tree.
pub mod checkout_cli;
pub mod checkouts;
pub mod cli;
pub mod clones;
pub mod code_cli;
pub mod config;
pub mod engagement;
pub mod engine;
pub mod forge;
pub mod index;
pub mod links;
pub mod list_cli;
pub mod registry;
pub mod repo_key;
pub mod revoke;
