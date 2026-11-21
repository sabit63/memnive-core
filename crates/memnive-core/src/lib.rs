//! The Memnive core: the sole owner of the SQLite database.
//!
//! Stores conversation records and the knowledge built from them, and serves
//! lexical search (FTS5), vector search and retrieval over them. The Worker
//! and embedders never touch SQLite; they call the operations of this crate.
