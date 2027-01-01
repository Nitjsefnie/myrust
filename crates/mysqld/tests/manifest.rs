// Copyright (c) 2026, the myrust contributors.

//! `mysqld.my` beside the program and in the data directory. What is expected was taken from a MySQL 9.7.4.

use std::fs;
use std::process::Command;

const NOT_LOADED: &str = "Failed to load components from manifest file";
const NOT_PARSED: &str = "Could not parse 'components' attribute from manifest file.";

/// The file beside the program, the one in the data directory (`-`: none), the numbers of the errors on the way, the reason in the log
/// (empty: the server starts)
const CASES: [(&str, &str, &[u32], &str); 12] = [
    ("-", r#"{ "components": "file://nix" }"#, &[], ""),
    (r#"{ "components": "file://nix" }"#, "-", &[1126, 3529], NOT_LOADED),
    (r#"{ "components": "nix" }"#, "-", &[3527], NOT_LOADED),
    (r#"{ "components": "x://nix" }"#, "-", &[3528], NOT_LOADED),
    (r#"{ "components": "" }"#, "-", &[], ""),
    (r#"{ "components": 1 }"#, "-", &[], NOT_PARSED),
    ("[1]", "-", &[], NOT_PARSED),
    ("{ ", "-", &[], NOT_PARSED),
    (r#"{ "read_local_manifest": true }"#, "-", &[], ""),
    (r#"{ "read_local_manifest": true }"#, "", &[], ""),
    (
        r#"{ "read_local_manifest": true }"#,
        r#"{ "components": ",,file://nix" }"#,
        &[1126, 3529],
        NOT_LOADED,
    ),
    // What a component asks for before the options are read does not know the others.
    (
        r#"{ "components": "file://component_validate_password" }"#,
        "-",
        &[3536],
        NOT_LOADED,
    ),
];

#[test]
fn a_server_without_a_component_of_its_manifest_does_not_start() {
    let dir = std::env::temp_dir().join(format!("myrust-manifest-{}", std::process::id()));
    let data = dir.join("data");
    fs::create_dir_all(&data).unwrap();
    let program = dir.join("mysqld");
    fs::copy(env!("CARGO_BIN_EXE_mysqld"), &program).unwrap();
    for (global, local, errors, reason) in CASES {
        for (file, text) in [(dir.join("mysqld.my"), global), (data.join("mysqld.my"), local)] {
            let _ = fs::remove_file(&file);
            if text != "-" {
                fs::write(&file, text).unwrap();
            }
        }
        let mut command = Command::new(&program);
        command.arg("--no-defaults").arg("--help").arg("--datadir").arg(&data);
        let done = command.output().unwrap();
        let told = String::from_utf8(done.stderr).unwrap();
        let numbers: Vec<u32> = told
            .lines()
            .filter_map(|line| line.strip_prefix("mysqld: Unknown error ")?.parse().ok())
            .collect();
        let case = format!("{global} {local}: {told}");
        assert_eq!(numbers, errors, "{case}");
        assert_eq!(done.status.code(), Some(i32::from(!reason.is_empty())), "{case}");
        assert_eq!(told.contains("[MY-013709]"), !reason.is_empty(), "{case}");
        assert!(told.contains(reason), "{case}");
    }
    fs::remove_dir_all(&dir).unwrap();
}
