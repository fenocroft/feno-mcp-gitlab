#[test]
fn tools_json_is_an_offline_array() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_feno-mcp-gitlab"))
        .arg("--tools-json")
        .env_remove("GITLAB_TOKEN")
        .env_remove("GITLAB_URL")
        .output()
        .expect("run binary");
    assert!(output.status.success());
    let tools: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(tools.as_array().unwrap().len(), 8);
}
