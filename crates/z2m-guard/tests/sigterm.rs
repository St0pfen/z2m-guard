//! Container runtimes stop the process with SIGTERM. As PID 1 the default
//! disposition is not applied, so the binary must handle SIGTERM itself and
//! exit cleanly instead of being SIGKILLed after the stop timeout.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[test]
fn sigterm_exits_cleanly() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_z2m-guard"))
        .env("Z2M_GUARD_MQTT_URL", "mqtt://127.0.0.1:1")
        // A username is the default; without a password the config check
        // refuses to start (issue #40) and the test would never see the listener.
        .env("Z2M_GUARD_MQTT_PASSWORD", "test")
        .env("Z2M_GUARD_BIND", "127.0.0.1:0")
        .env("Z2M_GUARD_DISCOVERY", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn z2m-guard");

    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line.contains("http listening") {
                let _ = tx.send(());
            }
            out.push_str(&line);
            out.push('\n');
        }
        out
    });

    rx.recv_timeout(Duration::from_secs(5))
        .expect("http listener never came up");

    let pid = child.id();
    let killed = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .expect("send SIGTERM");
    assert!(killed.success(), "kill -TERM failed");

    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                panic!("process did not exit within 3 s of SIGTERM");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };

    let out = reader.join().expect("stdout reader panicked");
    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM must be handled, not kill the process by default; output:\n{out}"
    );
    assert!(
        out.contains("shutdown requested"),
        "graceful shutdown path did not run; output:\n{out}"
    );
}
