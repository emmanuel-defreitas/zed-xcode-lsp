use std::{fs, process::Command};

#[test]
fn sourcekit_startup_preserves_existing_xcode_configuration() {
    let root = std::env::temp_dir().join(format!("zed-sourcekit-startup-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let config = root.join("buildServer.json");
    let plain = r#"{"name":"sweetpad","argv":["sweetpad","bsp","serve"]}"#;
    fs::write(&config, plain).unwrap();
    // Run a harmless stand-in for the toolchain process even on non-macOS CI hosts.
    std::os::unix::fs::symlink("/bin/echo", root.join("sourcekit-lsp")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_zed-xcode-lsp"))
        .current_dir(&root)
        .env("PATH", &root)
        .args(["sourcekit", "--", "--version"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"--version\n");
    assert_eq!(fs::read_to_string(config).unwrap(), plain);
    assert!(!root.join(".gitignore").exists());
    fs::remove_dir_all(root).unwrap();
}
