#[tokio::main]
async fn main() -> anyhow::Result<()> {
    herdr_trackr::set_process_name()?;
    herdr_trackr::mcp::serve().await
}
