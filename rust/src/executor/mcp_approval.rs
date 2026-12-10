//! Optional operator input, snapshotted by the backend before any managed shell starts.
//! No provider discovery, command strings, argv, or mutable per-project MCP config.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry { version: u8, alma: Profile }

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    #[serde(skip_serializing)]
    workspaces: Vec<Scope>,
    server: PathBuf,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    node: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    math_reference: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_packages: Option<PathBuf>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope { project_id: Uuid, workspace_id: Uuid }

pub(super) struct Approvals { source: PathBuf, alma: Profile }
impl Approvals {
    pub(super) fn load() -> Option<Arc<Self>> {
        let file = PathBuf::from(std::env::var_os("TRACKR_MCP_APPROVALS")?);
        let load = || -> Result<Self> {
            if !file.is_absolute() || fs::canonicalize(&file).ok().as_ref() != Some(&file) { return Err("approval registry must have a canonical absolute path".into()); }
            let fd = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(&file).map_err(|e| e.to_string())?;
            let stat = fd.metadata().map_err(|e| e.to_string())?;
            if !stat.is_file() || stat.nlink() != 1 || stat.mode() & 0o222 != 0 || ![0, unsafe { libc::geteuid() }].contains(&stat.uid()) || stat.len() > 64 * 1024 {
                return Err("approval registry must be a bounded, read-only, operator-owned regular file".into());
            }
            let mut bytes = Vec::with_capacity(stat.len() as usize);
            fd.take(65537).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            if bytes.len() > 65536 { return Err("oversized approval registry".into()); }
            let Registry { version, alma } = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let p = &alma;
            let installed = |path: &Path| path.is_absolute() && fs::canonicalize(path).ok().as_deref() == Some(path);
            if version != 1 || !installed(&p.server) || !p.server.is_file() || !p.server.ends_with("mcp/mathematical-translation/server.py") || p.sha256.len() != 64 || !p.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) ||
                p.node.as_ref().is_some_and(|v| !installed(v) || !v.ends_with("node") || !v.is_file()) ||
                p.math_reference.as_ref().is_some_and(|v| !installed(v) || !v.is_file()) ||
                p.probe_packages.as_ref().is_some_and(|v| !installed(v) || !v.is_dir()) ||
                alma.workspaces.is_empty() || alma.workspaces.iter().any(|s| s.project_id.is_nil() || s.workspace_id.is_nil()) {
                return Err("invalid ALMA installation or workspace scope".into());
            }
            Ok(Self { source: file.clone(), alma })
        };
        load().map(Arc::new).map_err(|e| eprintln!("Trackr MCP connection disabled: {e}")).ok()
    }
    pub(super) fn select(&self, project: Uuid, workspace: Option<Uuid>, cwd: &Path) -> Option<&Profile> {
        let p = &self.alma;
        let workspace = workspace?;
        let cwd = fs::canonicalize(cwd).ok()?;
        if [&self.source, &p.server].into_iter().chain(p.node.iter()).chain(p.math_reference.iter()).chain(p.probe_packages.iter()).any(|v| v.starts_with(&cwd)) { return None; }
        self.alma.workspaces.iter().any(|s| s.project_id == project && s.workspace_id == workspace).then_some(p)
    }
}
