mod contract;
mod gitlab;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    if std::env::args().any(|arg| arg == "--tools-json") {
        println!("{}", serde_json::to_string(&contract::tools())?);
        return Ok(());
    }
    feno_plugin_sdk::init_tracing();
    feno_plugin_sdk::serve_tools_events(gitlab::GitLab::from_env()?).await
}
