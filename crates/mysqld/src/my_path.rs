// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/mf_pack.cc, mysys/mf_loadpath.cc, mysys/mf_format.cc, mysys/mf_dirname.cc,
// mysys/my_symlink.cc.

//! File names as text, where the form of the result can be seen in a variable or in the error log.

use std::fs;

/// `dirname_length`: the directory at the front, with its `/`.
pub fn dirname_length(path: &str) -> usize {
    path.rfind('/').map_or(0, |i| i + 1)
}

/// `cleanup_dirname`: without `//`, `/./` and `x/../`.
pub fn cleanup_dirname(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    let names: Vec<&str> = path.split('/').collect();
    for (i, &part) in names.iter().enumerate() {
        match part {
            "" => {}
            "." if i > 0 || names.len() > 1 => {}
            ".." if parts.last().is_some_and(|&p| p != ".." && p != "~") => {
                parts.pop();
            }
            ".." if absolute && parts.is_empty() => {}
            _ => parts.push(part),
        }
    }
    let ends = matches!(names.last(), Some(&("" | "." | ".."))) && !parts.is_empty();
    format!(
        "{}{}{}",
        if absolute { "/" } else { "" },
        parts.join("/"),
        if ends { "/" } else { "" }
    )
}

/// `convert_dirname`: ends with `/`, unless it is empty.
pub fn convert_dirname(path: &str) -> String {
    if path.is_empty() || path.ends_with('/') {
        path.into()
    } else {
        format!("{path}/")
    }
}

/// `expand_tilde` for the own home directory, then `cleanup_dirname`: `unpack_filename`.
pub fn unpack_filename(path: &str) -> String {
    match (path.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => cleanup_dirname(&format!("{home}/{rest}")),
        _ => cleanup_dirname(path),
    }
}

/// `test_if_hard_path`
pub fn test_if_hard_path(path: &str) -> bool {
    path.starts_with('/') || path.starts_with("~/") && std::env::var("HOME").is_ok()
}

fn my_getwd() -> String {
    let dir = std::env::current_dir().map(|d| d.to_string_lossy().into_owned());
    convert_dirname(&dir.unwrap_or_default())
}

/// `my_load_path`: a relative path begins at `prefix`, one that begins with `.` in the current directory.
pub fn my_load_path(path: &str, prefix: &str) -> String {
    match path.strip_prefix("./") {
        Some(rest) => my_getwd() + rest,
        None if path.starts_with("..") => my_getwd() + path,
        None if test_if_hard_path(path) => path.into(),
        None => format!("{prefix}{path}"),
    }
}

/// `my_realpath`: without symbolic links; as it is when there is no such file.
pub fn my_realpath(path: &str) -> Result<String, std::io::Error> {
    fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned())
}

/// The place of the extension, with its dot: `fn_ext`.
pub fn fn_ext(path: &str) -> usize {
    let name = dirname_length(path);
    path[name..].find('.').map_or(path.len(), |i| name + i)
}

/// `fn_format`: a name without a directory gets `dir`, one without an extension gets `ext`.
pub fn fn_format(name: &str, dir: &str, ext: &str) -> String {
    let base = dirname_length(name);
    let mut path = if base == 0 {
        format!("{}{name}", convert_dirname(dir))
    } else if test_if_hard_path(name) {
        name.to_string()
    } else {
        // MY_RELATIVE_PATH
        format!("{}{name}", convert_dirname(dir))
    };
    if fn_ext(name) == name.len() {
        path += ext;
    }
    unpack_filename(&path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for (from, to) in [
            ("/a//b/./c/../d/", "/a/b/d/"),
            ("/usr/sbin/../", "/usr/"),
            ("../x", "../x"),
            ("/", "/"),
            ("/../x", "/x"),
            ("a/..", ""),
        ] {
            assert_eq!(cleanup_dirname(from), to, "{from}");
        }
        assert_eq!(my_load_path("data/", "/base/"), "/base/data/");
        assert_eq!(fn_format("host", "/d/", ".err"), "/d/host.err");
        assert_eq!(fn_format("/x/log.txt", "/d/", ".err"), "/x/log.txt");
        assert_eq!(fn_format("log", "/d", ".err"), "/d/log.err");
    }
}
