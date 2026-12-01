#![cfg(unix)]

use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};

#[tokio::test]
async fn closed_stdout_does_not_interrupt_listener_shutdown() {
    let root = std::env::temp_dir().join(format!("rpi-listener-output-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let mut listener = Command::new(env!("CARGO_BIN_EXE_rpi-httpcore"))
        .args(["--port", "0", "--project"])
        .arg(&root)
        .arg("--registry")
        .arg(root.join("registry.json"))
        .arg("--rpi-bin")
        .arg(root.join("unused-native"))
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(listener.stdout.take().unwrap());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert!(line.contains("listening on 127.0.0.1:"), "{line:?}");
    drop(stdout);

    let signal = Command::new("kill")
        .args(["-INT", &listener.id().unwrap().to_string()])
        .status()
        .await
        .unwrap();
    assert!(signal.success());
    let status = tokio::time::timeout(Duration::from_secs(5), listener.wait())
        .await
        .unwrap()
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(status.success(), "listener shutdown exited with {status}");
}
