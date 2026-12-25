//! Telling the program itself to stop.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A running node, which does not outlive the test.
struct Program(Child, String);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn call(address: &str, method: &str, path: &str, body: &str) -> std::io::Result<Value> {
    let mut stream = TcpStream::connect(address)?;
    let length = body.len();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nhost: {address}\r\nconnection: close\r\n\
         content-type: application/json\r\ncontent-length: {length}\r\n\r\n{body}"
    )?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    let (_, body) = answer.split_once("\r\n\r\n").unwrap_or_default();
    Ok(serde_json::from_str(body)?)
}

fn start(scratch: &std::path::Path) -> Program {
    let address = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    let child = Command::new(env!("CARGO_BIN_EXE_ruskdb"))
        .args(["serve", "--storage", "memory://", "--commit-interval-ms", "5", "--listen", &address])
        .arg("--scratch-dir")
        .arg(scratch)
        .env_remove("RUSKDB_ADMIN_KEY")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let program = Program(child, address);
    let begun = Instant::now();
    while call(&program.1, "GET", "/", "").is_err() {
        assert!(begun.elapsed() < Duration::from_secs(60), "it does not answer");
        std::thread::sleep(Duration::from_millis(20));
    }
    program
}

#[test]
fn signals_end_what_clients_wait_for() {
    for signal in ["TERM", "INT"] {
        let scratch = tempfile::tempdir().unwrap();
        let mut program = start(scratch.path());
        let address = program.1.clone();
        let lines: String = (0..20).map(|n| format!("{{\"index\":{{}}}}\n{{\"n\":{n}}}\n")).collect();
        assert_eq!(call(&address, "POST", "/a/_bulk", &lines).unwrap()["errors"], false);

        // It would take twenty minutes.
        let copy = json!({ "source": { "index": "a", "size": 1 }, "dest": { "index": "b" } }).to_string();
        let client = std::thread::spawn({
            let address = address.clone();
            move || call(&address, "POST", "/_reindex?requests_per_second=0.0166", &copy)
        });
        let begun = Instant::now();
        while call(&address, "GET", "/b/_count", "").unwrap()["count"] != 1 {
            assert!(begun.elapsed() < Duration::from_secs(60), "it copies nothing");
            std::thread::sleep(Duration::from_millis(20));
        }

        let sent = Command::new("kill").args(["-s", signal, &program.0.id().to_string()]).status().unwrap();
        assert!(sent.success());
        let begun = Instant::now();
        let ended = loop {
            if let Some(status) = program.0.try_wait().unwrap() {
                break status;
            }
            assert!(begun.elapsed() < Duration::from_secs(30), "{signal} does not end it");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(ended.success(), "{signal}: {ended}");
        let answer = client.join().unwrap().unwrap();
        assert_eq!((&answer["created"], &answer["total"]), (&json!(1), &json!(20)), "{answer}");
        assert_eq!(answer["canceled"], "the node is shutting down");
    }
}
