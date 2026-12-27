//! Core domain types, configuration, provider contract, token storage, SQLite state store, and sync engine.

pub mod auth;
pub mod config;
pub mod engine;
pub mod error;
pub mod model;
pub mod provider;
pub mod store;

pub use engine::{SyncEngine, SyncOptions};
