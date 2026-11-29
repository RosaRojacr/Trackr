mod tui;

use clap::Parser;

#[derive(Parser)]
#[command(name = "herdr-trackr-tui", about = "Native Trackr dashboard")]
struct Arguments {
    /// Local HTTP backend origin; defaults to TASK_TRACKER_API_URL or http://127.0.0.1:8000.
    #[arg(long)]
    api_url: Option<String>,
    /// Disable animated project-tab scrolling.
    #[arg(long)]
    reduce_motion: bool,
    /// Internal global shortcut delivery: exact existing dashboard socket; requires --screenshot-hotkey-action. No backend discovery or key injection.
    #[arg(long, requires = "screenshot_hotkey_action", conflicts_with_all = ["api_url", "reduce_motion"])]
    screenshot_hotkey_socket: Option<std::path::PathBuf>,
    /// Send take, prompt, or clear to the explicitly supplied dashboard socket and exit.
    #[arg(long, value_enum, requires = "screenshot_hotkey_socket")]
    screenshot_hotkey_action: Option<herdr_trackr::window_control::ScreenshotHotkeyAction>,
}

fn main() -> anyhow::Result<()> {
    herdr_trackr::set_process_name()?;
    let arguments = Arguments::parse();
    if let (Some(socket), Some(action)) = (&arguments.screenshot_hotkey_socket, arguments.screenshot_hotkey_action) {
        return herdr_trackr::window_control::send_screenshot_hotkey(socket, action);
    }
    let api = arguments
        .api_url
        .or_else(|| std::env::var("TASK_TRACKER_API_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:8000".into());
    let url = reqwest::Url::parse(&api)?;
    anyhow::ensure!(
        url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "The API URL must be a local HTTP origin such as http://127.0.0.1:8000."
    );
    tui::run(
        url.as_str().trim_end_matches('/').to_owned(),
        arguments.reduce_motion,
    )
}

#[cfg(test)]
mod hotkey_cli_tests {
    use super::*;

    #[test]
    fn action_delivery_requires_a_pair_and_cannot_launch_a_dashboard() {
        assert!(Arguments::try_parse_from([
            "herdr-trackr-tui", "--screenshot-hotkey-action", "take",
        ]).is_err());
        assert!(Arguments::try_parse_from([
            "herdr-trackr-tui", "--screenshot-hotkey-socket", "/private/events",
            "--screenshot-hotkey-action", "take", "--api-url", "http://127.0.0.1:18002",
        ]).is_err());
    }
}
