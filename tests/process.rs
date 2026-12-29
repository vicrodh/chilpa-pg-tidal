use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};

/// openSUSE's certificates are links to a folder the sandbox may not show.
#[test]
fn it_answers_where_no_system_certificate_can_be_read() {
    let profile = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    let mut plugin = Command::new(env!("CARGO_BIN_EXE_plugin"))
        .env_remove("SSL_CERT_FILE")
        .envs([("SSL_CERT_DIR", empty.path())])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"data_dir": profile.path(), "cache_dir": profile.path()}});
    let mut input = plugin.stdin.take().unwrap();
    writeln!(input, "{request}").unwrap();
    let mut answer = String::new();
    std::io::BufReader::new(plugin.stdout.take().unwrap()).read_line(&mut answer).unwrap();
    drop(input);
    assert!(plugin.wait().unwrap().success());
    let answer: Value = serde_json::from_str(&answer).expect("an answer to initialize");
    assert!(answer.get("result").is_some(), "{answer}");
}
