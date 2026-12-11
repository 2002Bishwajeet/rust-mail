//! The `rust-mail-mcp` binary (what `rust-mail mcp` runs) against a temporary store.

use std::path::Path;
use std::process::Stdio;

use mail_store::{KeySource, Store, TestKey};
use rmcp::ServiceExt;
use tempfile::TempDir;
use tokio::process::{Child, Command};

fn spawn(data_home: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_rust-mail-mcp"))
        .env("XDG_DATA_HOME", data_home)
        .env("RUST_MAIL_TEST_KEY", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn store_in(data_home: &Path) {
    let dir = data_home.join("rust-mail");
    std::fs::create_dir_all(&dir).unwrap();
    Store::open(&dir.join("mail.db"), &TestKey.key().unwrap()).unwrap();
}

#[tokio::test]
async fn answers_tools_list_and_exits_cleanly_when_stdin_closes() {
    let data_home = TempDir::new().unwrap();
    store_in(data_home.path());
    let mut child = spawn(data_home.path());
    let io = (child.stdout.take().unwrap(), child.stdin.take().unwrap());
    let client = ().serve(io).await.unwrap();

    let mut tools: Vec<String> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    tools.sort();
    client.cancel().await.unwrap();

    let status = child.wait().await.unwrap();
    assert_eq!(
        (tools, status.success()),
        (
            [
                "create_draft",
                "list_mailboxes",
                "read_message",
                "read_thread",
                "search"
            ]
            .map(String::from)
            .to_vec(),
            true
        )
    );
}

#[tokio::test]
async fn refuses_to_start_without_a_store() {
    let data_home = TempDir::new().unwrap();
    let output = spawn(data_home.path()).wait_with_output().await.unwrap();
    assert_eq!(
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).contains("no mail store")
        ),
        (false, true)
    );
}
