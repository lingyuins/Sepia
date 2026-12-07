#[tokio::test]
async fn windows_absolute_database_path_is_supported() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nested").join("windows.db");
    let store = sepia_gateway::Store::connect(&path).await.unwrap();
    assert!(!store.initialized().await.unwrap());
}

#[tokio::test]
async fn relative_data_directory_keeps_database_and_master_key_at_requested_location() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let startup = tempfile::tempdir().unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_sepia-gateway"))
        .current_dir(startup.path())
        .env("SEPIA_DATA_DIR", "data")
        .env("SEPIA_LISTEN", "127.0.0.1:0")
        .env("SEPIA_DEV_INSECURE_KEYSTORE", "1")
        .env_remove("SEPIA_MASTER_KEY")
        .env_remove("SEPIA_HANDOFF_PARENT_PID")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.starts_with("Sepia gateway listening") {
                return true;
            }
        }
        false
    })
    .await;
    child.kill().await.ok();
    child.wait().await.unwrap();
    assert!(ready.unwrap(), "gateway exited before listening");
    assert!(startup.path().join("data/sepia.db").is_file());
    assert!(startup.path().join("data/development-master-key").is_file());
    assert!(!startup.path().join("data/data").exists());
}
