//! Stores files in a table as bytea chunks, using psql and plain INSERT/SELECT.

mod hex;
mod psql;
mod store;

pub use store::{call, define, Store};
