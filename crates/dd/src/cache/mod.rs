// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/cache/, sql/dd/impl/cache/.

//! Where the objects are: in the storage behind [`StorageAdapter`], and in memory in the caches of [`Dictionary`]. A
//! session asks and changes through [`DictionaryClient`].

mod dictionary;
mod dictionary_client;
mod dictionary_tables;
mod sdi_files;
mod storage_adapter;

pub use dictionary::*;
pub use dictionary_client::*;
pub use dictionary_tables::*;
pub use sdi_files::*;
pub use storage_adapter::*;
