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
