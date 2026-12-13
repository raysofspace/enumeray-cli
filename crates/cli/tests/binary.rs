use std::process::Command;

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
fn sharing_parse_errors_are_redacted_and_structured() {
    let share = "sh_0123456789abcdef0123456789abcdef";
    for (command, args) in [
        (
            "share",
            vec!["share", "--name=first", "--name", "private-argument"],
        ),
        ("share", vec!["share", "--name=First\tSecond"]),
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
