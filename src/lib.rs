//! Хранение файлов в таблице чанками bytea, через psql и простые INSERT/SELECT.

mod hex;
mod psql;
mod store;

pub use store::{define, Store};
