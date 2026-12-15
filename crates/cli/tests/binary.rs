use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const SERVICE_RUN_ID: &str = "550e8400-e29b-41d4-a716-446655440003";

#[test]
fn identifies_the_development_build() {
    for flag in ["-h", "--help", "--version"] {
        let out = Command::new(env!("CARGO_BIN_EXE_enumeray"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("enumeray"));
        if flag == "--version" {
            assert!(text.contains(env!("CARGO_PKG_VERSION")));
            assert!(text.contains("API major 2"));
        } else {
            assert!(text.contains("Development build"));
        }
    }
}

#[test]
fn rejects_unsupported_invocations_without_echoing_arguments() {
    for args in [
        vec![],
        vec!["share", "one", "two"],
        vec!["--help", "private-argument"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_enumeray"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(error.contains("--help"));
        assert!(!error.contains("private-argument"));
    }
}

#[test]
fn sharing_help_needs_neither_a_deployment_nor_a_workspace() {
    for args in [
        vec!["share", "--help"],
        vec!["shares", "-h"],
        vec!["runs", "--help"],
        vec!["status", "--help"],
        vec!["logs", "--help"],
        vec!["cancel", "--help"],
        vec!["describe", "--help"],
        vec!["access", "invite", "--help"],
        vec!["access", "accept", "-h"],
        vec!["access", "list", "--help"],
        vec!["access", "revoke", "--help"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_enumeray"))
            .args(args)
            .args(["-C", "/nonexistent/enumeray-workspace"])
            .env("ENUMERAY_CONFIG", "/nonexistent/enumeray-config.json")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn retained_run_commands_reach_configuration_from_a_search_only_directory() {
    let fixture = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("enumeray-runs-{}", uuid::Uuid::new_v4()));
    let directory = fixture.join("search-only");
    let file = fixture.join("file");
    fs::create_dir_all(&directory).unwrap();
    fs::write(&file, b"ordinary file").unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o100)).unwrap();
    let invoke = |args: &[&str], options: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_enumeray"))
            .current_dir(&directory)
            .arg("--json")
            .args(args)
            .args(options)
            .env("ENUMERAY_CONFIG", "relative-config.json")
            .output()
            .unwrap()
    };
    let joined = format!("--run-id={SERVICE_RUN_ID}");
    let commands = [
        vec!["runs"],
        vec!["status", "--run-id", SERVICE_RUN_ID, "--outputs"],
        vec!["status", "--outputs", joined.as_str()],
        vec!["logs", "--run-id", SERVICE_RUN_ID, "--stream", "stderr"],
        vec!["logs", "--follow", "--stream=all", joined.as_str()],
        vec!["cancel", "--run-id", SERVICE_RUN_ID],
        vec!["cancel", "--wait", joined.as_str()],
        vec!["collect", "--run-id", SERVICE_RUN_ID],
        vec![
            "collect",
            joined.as_str(),
            "--file",
            "reports/summary.csv",
            "--output",
            "recovered",
            "--wait",
        ],
    ];
    let invocations = commands.map(|args| {
        (
            args[0],
            [
                invoke(&args, &[]),
                invoke(&args, &["-C", "."]),
                invoke(&args, &["-C", ".."]),
            ],
            [
                invoke(&args, &["-C", "../missing"]),
                invoke(&args, &["-C", "../file"]),
            ],
        )
    });
    fs::remove_dir(&directory).unwrap();
    fs::remove_file(&file).unwrap();
    fs::remove_dir(&fixture).unwrap();

    for (command, valid, rejected) in invocations {
        for output in valid {
            assert_eq!(output.status.code(), Some(2));
            let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(body["command"], command);
            assert_eq!(body["event"], "error");
            assert_eq!(body["data"]["message"], "ENUMERAY_CONFIG must be absolute");
        }
        for output in rejected {
            assert_eq!(output.status.code(), Some(1));
            let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(body["command"], command);
            assert_eq!(body["event"], "error");
            assert_eq!(body["data"]["code"], "local_error");
            assert_eq!(
                body["data"]["message"],
                "Could not access a safe local path"
            );
        }
    }
}

#[test]
fn service_run_commands_reject_bad_selectors_before_deployment_lookup() {
    let uppercase = SERVICE_RUN_ID.to_uppercase();
    for args in [
        vec!["status", "--run-id", "invalid", "--outputs"],
        vec!["status", "--run-id", uppercase.as_str(), "--outputs"],
        vec!["status", "--run-id", SERVICE_RUN_ID],
        vec!["status", "--run-id", SERVICE_RUN_ID, "--watch", "--outputs"],
        vec!["status", "--run-id", SERVICE_RUN_ID, "--watch"],
        vec![
            "status",
            "LocalAlias",
            "--run-id",
            SERVICE_RUN_ID,
            "--outputs",
        ],
        vec![
            "status",
            "--run-id",
            SERVICE_RUN_ID,
            "--run-id",
            SERVICE_RUN_ID,
            "--outputs",
        ],
        vec!["logs", "--run-id"],
        vec!["logs", "--run-id", "invalid"],
        vec!["logs", "--run-id", uppercase.as_str()],
        vec!["logs", "LocalAlias", "--run-id", SERVICE_RUN_ID],
        vec!["logs", "--run-id", SERVICE_RUN_ID, "LocalAlias"],
        vec![
            "logs",
            "--run-id",
            SERVICE_RUN_ID,
            "--run-id",
            SERVICE_RUN_ID,
        ],
        vec!["logs", "--run-id", SERVICE_RUN_ID, "--stream", "invalid"],
        vec!["cancel", "--run-id"],
        vec!["cancel", "--run-id", "invalid"],
        vec!["cancel", "--run-id", uppercase.as_str()],
        vec!["cancel", "LocalAlias", "--run-id", SERVICE_RUN_ID],
        vec!["cancel", "--run-id", SERVICE_RUN_ID, "LocalAlias"],
        vec![
            "cancel",
            "--run-id",
            SERVICE_RUN_ID,
            "--run-id",
            SERVICE_RUN_ID,
        ],
        vec!["cancel", "--run-id", SERVICE_RUN_ID, "--wait", "--wait"],
    ] {
        let command = args[0];
        let output = Command::new(env!("CARGO_BIN_EXE_enumeray"))
            .arg("--json")
            .args(args)
            .env("ENUMERAY_CONFIG", "relative-config.json")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stderr.is_empty());
        let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["command"], command);
        assert_eq!(body["event"], "error");
        assert_eq!(body["data"]["code"], "invalid_invocation");
    }
}

#[test]
fn sharing_parse_errors_are_redacted_and_structured() {
    let share = "sh_0123456789abcdef0123456789abcdef";
    for (command, args) in [
        (
            "share",
            vec!["share", "--name=first", "--name", "private-argument"],
        ),
        ("share", vec!["share", "--name=First\tSecond"]),
        ("runs", vec!["runs", "private-argument"]),
        (
            "access invite",
            vec!["access", "--json", "invite", share, "private-argument"],
        ),
        (
            "access accept",
            vec!["access", "accept", "private-argument"],
        ),
        (
            "access accept",
            vec![
                "access",
                "accept",
                "--invite-file=first",
                "--invite-file",
                "private-argument",
            ],
        ),
        (
            "submit",
            vec![
                "submit",
                share,
                "--invite-file=first",
                "--invite-file",
                "private-argument",
            ],
        ),
    ] {
        let mut invocation = Command::new(env!("CARGO_BIN_EXE_enumeray"));
        if !args.contains(&"--json") {
            invocation.arg("--json");
        }
        let output = invocation.args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stderr.is_empty());
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        assert!(!stdout.contains("private-argument"));
        let body: serde_json::Value = serde_json::from_str(stdout).unwrap();
        assert_eq!(body["command"], command);
        assert_eq!(body["event"], "error");
    }
}

#[test]
fn service_collection_rejects_combined_selectors_and_unsafe_file_paths_before_connecting() {
    for options in [
        vec!["--run-id", "invalid"],
        vec!["LocalAlias", "--run-id", SERVICE_RUN_ID],
        vec!["--run-id", SERVICE_RUN_ID, "--run-id", SERVICE_RUN_ID],
        vec!["--run-id", SERVICE_RUN_ID, "--file", "../summary.csv"],
        vec!["--file", "summary.csv", "--output", "recovered"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_enumeray"))
            .args(["--json", "collect"])
            .args(options)
            .env("ENUMERAY_CONFIG", "relative-config.json")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["command"], "collect");
        assert_eq!(body["event"], "error");
        assert_ne!(body["data"]["message"], "ENUMERAY_CONFIG must be absolute");
    }
}
