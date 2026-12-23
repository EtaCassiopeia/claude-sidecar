//! The daemon must keep serving after whatever was reading its stderr goes away.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    time::Duration,
};

/// Kills the daemon even when an assertion fails.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port()
}

#[test]
fn exec_survives_a_closed_stderr_pipe() {
    let port = free_port();
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_claude-sidecar"))
            .args(["--port", &port.to_string(), "--no-metrics"])
            .env("SIDECAR_ENV_REFRESH", "off")
            .env_remove("SIDECAR_DETACH")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sidecar"),
    );

    // The banner is printed after the port is bound and ends with a blank line.
    // Read all of it, then drop the reader: every later stderr write is EPIPE.
    let mut stderr = BufReader::new(daemon.0.stderr.take().expect("stderr pipe"));
    let mut line = String::new();
    while line != "\n" {
        line.clear();
        let n = stderr.read_line(&mut line).expect("read banner");
        assert_ne!(n, 0, "sidecar exited before finishing its banner");
    }
    drop(stderr);

    let body = r#"{"cmd":"echo","args":["still-alive"]}"#;
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set timeout");
    write!(
        stream,
        "POST /exec HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .expect("send request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");

    assert!(
        response.starts_with("HTTP/1.1 200") && response.contains("still-alive"),
        "expected a 200 with the command's output, got: {response:?}"
    );
}
