# How a file is ported

- **Read the C++ first, whole**, with the headers it leans on, then write its Rust. What is not in the C++ is not in the Rust; what is in it and
  not ported yet returns MySQL's "not supported" error (`ER_NOT_SUPPORTED_YET`) or stands as `todo!("sql/file.cc: function")` where no statement reaches it. Never a
  silent wrong answer, never an invented result.
- **Names stay**: `Item_func_length` → `ItemFuncLength`, `my_decimal_add` → `my_decimal_add`, a constant as it is. A module is named after its file. The first lines
  of a file are Oracle's copyright line and `// Ported from MySQL 9.7.4, <file>.`
- **Comments** say why, where the C++ says it and it is still true, shortened. What a function does stands in one line above it, if the name does not say it.
- **Errors** return `Result<_, Reported>` (server) or `Result<_, HaError>` (engine). The number, the arguments and the moment of an error or warning are part of the behaviour.
- **`unsafe`** only in a module made for it, whose head says why it is sound (`#![allow(unsafe_code)]` there; it is denied elsewhere).
- **Speed** is designed in: no allocation per row or per value where the C++ has none, no `dyn` call where an enum will do in a hot loop, no copy of a string to compare it.
  No tuning beyond that before it is measured in instructions.
- **Tests** compare with MySQL: expected values come from a real MySQL 9.7.4 or from its own unit tests (`unittest/gunit`), never from reading our own output. A test of a port covers
  the edges (NULL, empty, overflow, zero dates, multi-byte characters, the longest value). Keep them few and dense: tables of cases, not a function for each.
- **No special cases.** No code looks at a test's name, table or text.
- Tables and other data are generated from MySQL's sources by a script in `tools/`, whose output is checked in.
