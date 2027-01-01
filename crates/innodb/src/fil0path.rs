// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fil/fil0fil.cc (Fil_path), storage/innobase/include/fil0fil.h.
//! Where files may lie. Paths are text as the dictionary and the redo log have it; a relative one counts from the data directory.

use std::path::{Component, Path, PathBuf};

use crate::fil0fil::{fil_system, fil_system_global};

/// `Fil_path::get_real_path`: absolute, without links as far as the path exists; the rest is only cleaned.
pub fn get_real_path(path: &str) -> PathBuf {
    // Before the start the server is in its data directory already.
    let below_root = fil_system_global
        .try_get()
        .map_or_else(|| path.into(), |s| s.path(path));
    let full = std::path::absolute(below_root).unwrap_or_else(|_| path.into());
    let mut rest = Vec::new();
    let mut known = full.as_path();
    let base = loop {
        if let Ok(real) = known.canonicalize() {
            break real;
        }
        match (known.parent(), known.components().next_back()) {
            (Some(parent), Some(last)) => {
                rest.push(last);
                known = parent;
            }
            _ => break known.to_owned(),
        }
    };
    rest.iter().rev().fold(base, |mut path, part| {
        match part {
            Component::ParentDir => {
                path.pop();
            }
            part => path.push(part),
        }
        path
    })
}

/// `Fil_path::is_same_as`
pub fn fil_path_is_same_as(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && get_real_path(a) == get_real_path(b)
}

/// `Fil_path::is_ancestor`: `other` lies below the directory.
pub fn fil_path_is_ancestor(dir: &str, other: &str) -> bool {
    let (dir, other) = (get_real_path(dir), get_real_path(other));
    dir != other && other.starts_with(&dir)
}

/// `Fil_path::is_circular`: goes back up after a directory that is no link.
pub fn fil_path_is_circular(path: &str) -> bool {
    let first = path.find(|c| c != '/' && c != '.').unwrap_or(path.len());
    path[first..].find("/../").is_some_and(|at| {
        let up = fil_system().path(&path[..first + at]);
        !up.symlink_metadata().is_ok_and(|m| m.is_symlink())
    })
}

/// `Fil_path::is_relative_path`: `./x`, `../x` and `x/y`, not a name alone
pub fn fil_path_is_relative(path: &str) -> bool {
    !path.starts_with('/') && path.contains('/')
}

/// The directory of a file, with the last separator; the data directory of a name alone
pub fn fil_path_dirname(path: &str) -> &str {
    path.rfind('/').map_or("./", |at| &path[..=at])
}

/// `Fil_path::make` for a table with DATA DIRECTORY: `<directory>/<schema>/<table>.ibd`
pub fn fil_path_of_table(directory: &str, name: &str) -> String {
    let directory = fil_path_normalize(directory);
    format!("{}/{}.ibd", directory.trim_end_matches('/'), name)
}

/// `Fil_path::make`, of a file whose name is given whole: one with a directory stands for itself.
pub fn fil_path_make(directory: &str, name: &str) -> String {
    let directory = match directory {
        _ if ["/", "./", "../"].iter().any(|start| name.starts_with(start)) => return fil_path_normalize(name),
        "" => ".",
        directory => directory.trim_end_matches('/'),
    };
    fil_path_normalize(&format!("{directory}/{name}"))
}

/// `Fil_path::normalize`
pub fn fil_path_normalize(path: &str) -> String {
    path.replace('\\', "/")
}

/// The name as the dictionary keeps it: below the data directory it is a relative one.
pub fn fil_path_of_datafile(path: &str) -> String {
    let path = fil_path_normalize(path);
    if path.starts_with('/') {
        return path;
    }
    path.strip_prefix("./").unwrap_or(&path).to_owned()
}

/// `fil_path_is_known`: lies in a directory that the start looks through.
pub fn fil_path_is_known(path: &str) -> bool {
    fil_system()
        .scan_dirs()
        .iter()
        .any(|dir| fil_path_is_same_as(dir, path) || fil_path_is_ancestor(dir, path))
}

/// `Fil_path::is_directory_and_exists`
pub fn fil_path_is_directory(path: &str) -> bool {
    Path::is_dir(&fil_system().path(path))
}
