use std::process::Command;

#[test]
fn bundle_push_and_pull_outside_a_project() {
    let dir = std::env::temp_dir().join(format!("rizome-oci-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (command, code, args) in [
        ("bundle pull", "SIGNING_KEY_MISSING", &["bundle", "pull", "localhost:1/r:v"][..]),
        ("bundle pull", "BAD_INPUT", &["bundle", "pull", "r:v", "--insecure-skip-signature"]),
        ("bundle push", "BAD_SIGNATURE", &["bundle", "push", "nowhere", "localhost:1/r:v"]),
        ("rizome", "BAD_INPUT", &["bundle", "push", "nowhere"]),
        ("bundle", "NO_PROJECT", &["bundle", "main/1.0.0"]),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_rizome")).args(["--json", "-C"]).arg(&dir).args(args)
            .env_remove("RIZOME_SIGNING_PUBKEY").output().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!((out.status.code(), &v["command"], &v["errors"][0]["code"]), (Some(2), &command.into(), &code.into()), "{args:?}: {v}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
