//! Private managed-root connector. This is not the Trackr MCP stdio server.
use std::{env, fs, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Deserializer, Serialize};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::UnixStream, time::timeout};
use uuid::Uuid;

const VERSION: &str = "trackr.mcp-connect/1";
const PROVIDER: &str = "alma";
const TOOL: &str = "translate_latex";
const MAX_REPLY: usize = 4096;

#[derive(Parser)]
#[command(name = "trackr-mcp", about = "Connect an approved provider to this Trackr-managed OMP session")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Connect ALMA or verify the connection again. Requires a matching managed root and workspace approval.
    #[command(after_help = "Each check requires a new, successful translate_latex tools/call. You can't override the executable, URL, configuration file or workspace. There's no fallback to HTTP or global configuration.")]
    Connect { #[arg(value_enum)] provider: Provider },
}

#[derive(Clone, ValueEnum)]
enum Provider { Alma }

struct Session {
    socket: PathBuf,
    pid: u32,
    start_ticks: u64,
    cap: String,
}

impl Session {
    fn inherited() -> Result<Self> {
        let value = |key| env::var(key).with_context(|| format!("Missing {key}: run inside a compatible Trackr-managed OMP session"));
        let socket = PathBuf::from(env::var_os("TRACKR_MCP_SOCKET").context("No session connector: run inside a compatible Trackr-managed OMP session")?);
        ensure!(socket.is_absolute(), "Invalid session connector address");
        let pid = value("TRACKR_MCP_ROOT_PID")?.parse().context("Invalid session root PID")?;
        let start_ticks = value("TRACKR_MCP_ROOT_START_TICKS")?.parse().context("Invalid session root start ticks")?;
        ensure!(pid > 0, "Invalid session root PID");
        let cap = value("TRACKR_MCP_CAP")?;
        ensure!(cap.len() == 64 && cap.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "Invalid command capability");
        Ok(Self { socket, pid, start_ticks, cap })
    }

    fn authenticate(&self, socket: &UnixStream) -> Result<()> {
        let peer = socket.peer_cred().context("Cannot authenticate session connector")?;
        // SAFETY: geteuid has no arguments or preconditions.
        ensure!(peer.uid() == unsafe { libc::geteuid() } && peer.pid().and_then(|p| u32::try_from(p).ok()) == Some(self.pid), "Connector is not the expected session process");
        let mut pid = std::process::id();
        loop {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).context("Cannot verify session process ancestry")?;
            // comm may contain spaces and ')'. The tokens after its final ')' start at field 3.
            let (_, fields) = stat.rsplit_once(')').context("Invalid process stat")?;
            let mut fields = fields.split_ascii_whitespace();
            let parent: u32 = fields.nth(1).context("Missing parent PID")?.parse()?;
            if pid == self.pid {
                let ticks: u64 = fields.nth(17).context("Missing process start ticks")?.parse()?;
                ensure!(ticks == self.start_ticks, "The session process no longer has the expected start time");
                return Ok(());
            }
            ensure!(parent > 0 && parent != pid, "Connector is not an ancestor of this command");
            pid = parent;
        }
    }
}

#[derive(Serialize)]
struct Request<'a> { v: &'a str, provider: &'a str, nonce: &'a str, cap: &'a str }

// Optional means absent; an explicit null is not a recognized response field.
fn present_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<&'de str>, D::Error> {
    <&str>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply<'a> {
    v: &'a str,
    provider: &'a str,
    nonce: &'a str,
    ok: bool,
    #[serde(default, borrow, deserialize_with = "present_string")]
    tool: Option<&'a str>,
    #[serde(default, borrow, deserialize_with = "present_string")]
    error: Option<&'a str>,
}

fn verify_reply(bytes: &[u8], challenge: &str) -> Result<()> {
    ensure!(bytes.len() <= MAX_REPLY, "Session reply exceeds size limit");
    let body = bytes.strip_suffix(b"\n").context("Incomplete session reply")?;
    ensure!(!body.contains(&b'\n'), "Unexpected extra session frame");
    let reply: Reply = serde_json::from_slice(body).context("Invalid session reply")?;
    ensure!(reply.v == VERSION && reply.provider == PROVIDER && reply.nonce == challenge, "Incompatible or stale session reply");
    match (reply.ok, reply.tool, reply.error) {
        (true, Some(TOOL), None) => Ok(()),
        (false, None, Some(reason)) if !reason.is_empty() => bail!("Session refused ALMA connection: {reason:?}"),
        _ => bail!("Session did not verify ALMA's {TOOL} call"),
    }
}

async fn connect(session: &Session) -> Result<()> {
    let mut socket = UnixStream::connect(&session.socket).await.context("Managed session connector unavailable")?;
    session.authenticate(&socket)?;
    let mut nonce_buf = Uuid::encode_buffer();
    let nonce = Uuid::new_v4().simple().encode_lower(&mut nonce_buf);
    let mut request = serde_json::to_vec(&Request { v: VERSION, provider: PROVIDER, nonce, cap: &session.cap })?;
    request.push(b'\n');
    socket.write_all(&request).await?;
    let mut frame = [0; MAX_REPLY + 1];
    let mut used = 0;
    loop {
        let n = socket.read(&mut frame[used..]).await.context("Session reply unavailable")?;
        if n == 0 { break; }
        used += n;
        ensure!(used <= MAX_REPLY, "Session reply exceeds size limit");
    }
    verify_reply(&frame[..used], nonce)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    herdr_trackr::set_process_name()?;
    let Command::Connect { provider: Provider::Alma } = Cli::parse().command;
    timeout(Duration::from_secs(30), connect(&Session::inherited()?)).await.context("Timed out without a verified ALMA call")??;
    println!(r#"{{"provider":"{PROVIDER}","tool":"{TOOL}","verified":true}}"#);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_current_complete_tool_call_is_success() {
        let success = r#"{"v":"trackr.mcp-connect/1","provider":"alma","nonce":"fresh","ok":true,"tool":"translate_latex"}"#;
        let reply = format!("{success}\n");
        verify_reply(reply.as_bytes(), "fresh").unwrap();
        for invalid in [
            success.to_owned(), format!("{reply}{reply}"), reply.replace("fresh", "stale"),
            reply.replace("alma", "other"), reply.replace("/1", "/2"),
            reply.replace("translate_latex", "tools/list"), reply.replace("true", "false"),
            reply.replace("true", "true,\"error\":null"), reply.replace("true", "true,\"ok\":true"),
            reply.replace("true", "true,\"unexpected\":0"), reply.replace(",\"tool\":\"translate_latex\"", ""),
        ] { assert!(verify_reply(invalid.as_bytes(), "fresh").is_err()); }
        let refusal = reply.replace("true", "false").replace("\"tool\":\"translate_latex\"", "\"error\":\"workspace not approved\"");
        assert!(verify_reply(refusal.as_bytes(), "fresh").unwrap_err().to_string().contains("workspace not approved"));
    }

    #[test]
    fn no_provider_command_or_address_override() {
        for extra in [vec!["connect", "other"], vec!["connect", "alma", "--", "/bin/sh"], vec!["connect", "alma", "--url", "http://localhost"], vec!["connect"]] {
            assert!(Cli::try_parse_from(std::iter::once("trackr-mcp").chain(extra)).is_err());
        }
    }
}
