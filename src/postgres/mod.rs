//! The PostgreSQL adapter: state-file parser, scratch database, build,
//! catalog reader, renderer, planner, prune and the target state.

mod analyze;
mod build;
mod catalog;
mod custom;
mod expand;
mod lex;
mod overrides;
mod parse;
mod partitions;
mod plan;
mod policies;
mod privileges;
mod prune;
mod publications;
mod recover;
mod render;
mod scratch;
mod target;
mod unsupported;

pub use analyze::*;
pub use build::*;
pub use catalog::*;
pub use custom::*;
pub use expand::*;
pub use overrides::*;
pub use parse::*;
use partitions::*;
pub use partitions::CODE_PARTITION_CHANGE;
pub use plan::*;
use policies::*;
pub use policies::Policy;
pub use privileges::*;
pub use prune::*;
use publications::*;
pub use publications::{Publication, PublicationTable};
pub use render::*;
pub use scratch::*;
pub use target::*;
pub use unsupported::*;

/// Adapter result: errors are boxed, messages are what the user sees.
pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug)]
struct DbFail {
    text: String,
    code: String,
    message: String,
}

impl std::fmt::Display for DbFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for DbFail {}

fn keep_code(text: String, e: &crate::db::Error) -> Box<dyn std::error::Error + Send + Sync> {
    match crate::db::pg_error(e) {
        Some((code, message)) => Box::new(DbFail { text, code, message }),
        None => text.into(),
    }
}

// Schemas that belong to rizome and are never part of a user schema.
pub const STATE_SCHEMA: &str = "rizome_migration"; // engine state on targets
pub const TOOLS_SCHEMA: &str = "rizome_tools"; // plpgsql_check on scratch databases
