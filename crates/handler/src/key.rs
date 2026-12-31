// Copyright (c) 2006, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/key.h, include/my_base.h.

/// `MAX_KEY`: also the number that says "no key".
pub const MAX_KEY: u32 = 64;
pub const MAX_REF_PARTS: u32 = 16;
/// `MAX_KEY_LENGTH`
pub const MAX_KEY_LENGTH: u32 = 3072;

pub const HA_NOSAME: u32 = 1;
pub const HA_PACK_KEY: u32 = 2;
pub const HA_SPACE_PACK_USED: u32 = 4;
pub const HA_VAR_LENGTH_KEY: u32 = 8;
pub const HA_AUTO_KEY: u32 = 16;
pub const HA_BINARY_PACK_KEY: u32 = 32;
pub const HA_NULL_PART_KEY: u32 = 64;
pub const HA_FULLTEXT: u32 = 128;
pub const HA_UNIQUE_CHECK: u32 = 256;
pub const HA_SORT_ALLOWS_SAME: u32 = 512;
pub const HA_SPATIAL: u32 = 1024;
pub const HA_NULL_ARE_EQUAL: u32 = 2048;
pub const HA_GENERATED_KEY: u32 = 8192;
pub const HA_USES_COMMENT: u32 = 4096;
pub const HA_USES_PARSER: u32 = 16384;
pub const HA_USES_BLOCK_SIZE: u32 = 32768;
pub const HA_KEY_HAS_PART_KEY_SEG: u32 = 65536;
pub const HA_VIRTUAL_GEN_KEY: u32 = 1 << 18;
pub const HA_MULTI_VALUED_KEY: u32 = 1 << 19;

/// `ha_key_alg`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum KeyAlgorithm {
    #[default]
    SeSpecific,
    Btree,
    Rtree,
    Hash,
    Fulltext,
}

/// `ha_rkey_function`: how `index_read` compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RkeyFunction {
    ReadKeyExact,
    ReadKeyOrNext,
    ReadKeyOrPrev,
    ReadAfterKey,
    ReadBeforeKey,
    ReadPrefix,
    ReadPrefixLast,
    ReadPrefixLastOrPrev,
    MbrContain,
    MbrIntersect,
    MbrWithin,
    MbrDisjoint,
    MbrEqual,
    NearestNeighbor,
}

/// `key_part_map`: which leading parts of a key a search gives.
pub type KeyPartMap = u64;

/// `KEY_PART_INFO`
#[derive(Clone, Debug)]
pub struct KeyPart {
    /// The number of the field in the table.
    pub fieldnr: u16,
    /// Where the field stands in the record.
    pub offset: u32,
    pub null_offset: u32,
    pub null_bit: u8,
    /// Bytes of the value without the NULL byte and the length bytes; a prefix is shorter than its field.
    pub length: u16,
    /// Bytes of this part in a key buffer: `length`, the NULL byte and the length bytes.
    pub store_length: u16,
    /// `HA_BLOB_PART`, `HA_VAR_LENGTH_PART`, `HA_PART_KEY_SEG`, `HA_REVERSE_SORT`, …
    pub key_part_flag: u16,
}

pub const HA_PART_KEY_SEG: u16 = 4;
pub const HA_VAR_LENGTH_PART: u16 = 8;
pub const HA_BLOB_PART: u16 = 32;
pub const HA_REVERSE_SORT: u16 = 128;
pub const HA_BIT_PART: u16 = 1024;
/// `HA_KEY_BLOB_LENGTH`: the length bytes of a variable part of a key.
pub const HA_KEY_BLOB_LENGTH: u16 = 2;
pub const HA_KEY_NULL_LENGTH: u16 = 1;

/// `KEY`
#[derive(Clone, Debug, Default)]
pub struct Key {
    pub name: String,
    pub flags: u32,
    /// The parts the user named, then those of the primary key that the engine adds.
    pub key_part: Vec<KeyPart>,
    pub user_defined_key_parts: u16,
    pub key_length: u32,
    pub algorithm: KeyAlgorithm,
    pub is_algorithm_explicit: bool,
    pub is_visible: bool,
    pub block_size: u32,
    pub parser_name: Option<String>,
    pub comment: Vec<u8>,
    pub engine_attribute: Vec<u8>,
    pub secondary_engine_attribute: Vec<u8>,
}

impl Key {
    pub fn is_unique(&self) -> bool {
        self.flags & HA_NOSAME != 0
    }
}

/// A search key in the format of `key_copy`, with the parts it gives.
#[derive(Clone, Copy, Debug)]
pub struct KeyRange<'a> {
    pub key: &'a [u8],
    pub keypart_map: KeyPartMap,
    pub flag: RkeyFunction,
}
