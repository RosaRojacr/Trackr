# Trackr

Trackr is a local task board for work you do yourself and work you hand to coding agents. Plan a project in the browser, follow its tasks from the terminal, or script the queue from the command line. Each view uses the same Rust backend, so a task created in one is visible in the others.

## How it works

Each project has a Herdr workspace. Add a task for yourself or give an OMP agent a task with prerequisites. New projects start paused. Creating an agent-backed task can already start or reuse an idle agent; **Play** admits ready work. A human-only task needs neither an agent nor model credentials.

Use the terminal UI or browser dashboard for hands-on work. For automation, the `trackr-project`, `trackr-task` and `trackr-queue` commands return JSON. Trackr also exposes HTTP and MCP interfaces. The optional FastAPI adapter forwards requests to the same backend rather than keeping a separate task store.

Use a trusted single-user machine. The Rust and FastAPI HTTP listeners are **not authenticated**. Even on loopback, other local users can act with the backend owner's permissions. Do not expose them through a public proxy.

## Agent context

In the terminal UI, open **Agents → Context** to see what an agent is working with. Use **Breakdown View** to find instructions, messages and tool output by category, or **Chronological View** to follow the conversation in order. Select an entry to read its text and inspect its metadata.

The screenshot shows a live OMP session. The bar shows how much of the model window is in use and how much room remains before compaction. The selected **Instruction Files** entry shows what the agent loaded. Editing a future input changes the next request, not the loaded snapshot or the original file.

![Trackr Context in Breakdown View, showing token usage by category and the selected instruction files](assets/screenshots/trackr-context.png)

The public build lets you search published task information and organize a working copy. Live measurements and input editing require [compatible private companions](#context-and-private-companions).

## Upgrading and loading projects

Back up SQLite **and** your saves before upgrading. Use SQLite's online backup API for a live database; copying only the main file can miss committed WAL data. Startup migrates supported databases in place. Schema v2 retired Workflow records to offline history; newer enrollment markers are independent of the JSON save version. Use a pre-upgrade backup with an older backend.

Trackr writes **project save format 16**. Load validates versions 1–16 and upgrades older saves in memory, never rewriting the original. Missing legacy limits default to one parallel task and 16 agents. Versions through 15 get empty workspace goals where absent, including in archived boards. Empty Workflow placeholders are removed; retired work or node references, even in history, reject the whole import.

Use `trackr-project list-saves`, then `trackr-project load FILENAME` with a listed filename, not a path. Each load creates and selects a **new paused project** with fresh identities and a new workspace request. Saved attempts are evidence, not permission to resume or retry. If the binding isn't ready, check the returned `project.id` with `trackr-project list` instead of loading again. Update any project pin explicitly.

## Build from source

Target: **Linux x86-64**. Use a recent stable Rust toolchain (edition 2024; Rust 1.98 recommended), a C compiler and linker, `pkg-config`, and development files for `libsystemd` and libpng 1.6. The terminal UI needs `libpng16.so.16` even without images. On Fedora install `gcc pkgconf-pkg-config systemd-devel libpng-devel`; on Debian or Ubuntu install `build-essential pkg-config libsystemd-dev libpng-dev`. SQLite and the browser assets are built in. The Rust application doesn't require Python or Node.

From the repository root, build the application and command-line clients using the vendored Rust dependencies:

```sh
cargo build --no-default-features --locked --offline --release --manifest-path rust/Cargo.toml --bins
cargo build --no-default-features --locked --offline --release --manifest-path agent_tools/Cargo.toml --bins
```

The paths below assume Cargo's default target directories. If you set `CARGO_TARGET_DIR`, use its `release/` directory instead. Building Trackr does **not** install the native companions. For a credentials-free tryout, build Herdr below and skip to [Try your first task](#try-your-first-task).

### Native companions

These separate builds need network access for uncached dependencies. Work outside Trackr and any ancestor Cargo configuration: Trackr's vendored dependencies are only for its own two crates. Use fresh source directories, not an existing installation. Check the pinned downloads and patches before running code.

**Herdr** manages the workspaces. Stock v0.8.0 and the workspace patch alone are insufficient. With Rustup's `1.96.1` toolchain, Zig `0.15.2`, C/C++ build tools, `curl`, `jq`, `sha256sum`, `tar` and GNU `patch`, run from the Trackr root. Set `ZIG` to the absolute Zig executable. This follows the [Herdr manifest](native/herdr-workspace.json), including its required second patch.

```sh
HERDR_BUILD=$(mktemp -d /tmp/trackr-herdr.XXXXXXXX) && (
  set -eu
  export ZIG="${ZIG:?Set ZIG to the absolute path of Zig 0.15.2}"
  test "$("$ZIG" version)" = 0.15.2
  src=$PWD
  m=$src/native/herdr-workspace.json
  cd "$HERDR_BUILD"
  curl -fLsS "$(jq -er .base_source "$m")" -o source.tar.gz
  printf '%s  source.tar.gz\n' "$(jq -er .base_archive_sha256 "$m")" | sha256sum -c -
  tar -xzpf source.tar.gz
  cd herdr-0.8.0
  apply_patch() {
    patchfile=$src/$(jq -er "$1" "$m")
    hash=$(jq -er "$2" "$m")
    printf '%s  %s\n' "$hash" "$patchfile" | sha256sum -c -
    patch --batch --forward --fuzz=0 -p1 -i "$patchfile"
  }
  apply_patch .patch .patch_sha256
  apply_patch .guard_overlay.path .guard_overlay.sha256
  CARGO_TARGET_DIR="$HERDR_BUILD/target" cargo +1.96.1 build --locked --release
)
export HERDR_BIN="$HERDR_BUILD/target/release/herdr"
```

**Oh My Pi (OMP)** is required for the launcher and managed agents. The [public OMP manifest](native/omp-integrated.json) pins v18.22.1, one consolidated patch and two official prebuilt Linux x64 native addons. Don't apply the historical 18.2.6 patches or a private overlay. On a CPU supporting both native variants, install Git and Bun 1.4.4, then run from the Trackr root:

```sh
OMP_BUILD=$(mktemp -d /tmp/trackr-omp.XXXXXXXX) && (
  set -eu
  m=$PWD/native/omp-integrated.json
  patchfile=$PWD/$(jq -er '.patch_order[0].path' "$m")
  printf '%s  %s\n' "$(jq -er '.patch_order[0].sha256' "$m")" "$patchfile" | sha256sum -c -
  cd "$OMP_BUILD"
  git clone --depth 1 --branch v18.22.1 "$(jq -er .base_source "$m")" source
  cd source
  test "$(git rev-parse HEAD)" = "$(jq -er .base_git_head "$m")"
  patch --batch --forward --fuzz=0 -p1 -i "$patchfile"
  exe=$OMP_BUILD/upstream-omp
  curl -fLsS "$(jq -er .official_native_inputs.standalone_url "$m")" -o "$exe"
  printf '%s  %s\n' "$(jq -er .official_native_inputs.standalone_sha256 "$m")" "$exe" | sha256sum -c -
  chmod 700 "$exe"
  mkdir -p "$OMP_BUILD/profile" packages/natives/native
  for v in baseline modern; do
    env -i HOME="$OMP_BUILD/profile" PATH=/usr/bin:/bin PI_NATIVE_VARIANT="$v" "$exe" --help >/dev/null
    name=pi_natives.linux-x64-$v.node
    addon=$OMP_BUILD/profile/.omp/natives/18.22.1/$name
    hash=$(jq -er --arg name "$name" '.official_native_inputs.addons[$name]' "$m")
    printf '%s  %s\n' "$hash" "$addon" | sha256sum -c -
    cp "$addon" packages/natives/native/
  done
  test "$(bun --version)" = 1.4.4
  bun install --frozen-lockfile --ignore-scripts
  bun --cwd=packages/coding-agent run gen:rpc
  bun --cwd=packages/coding-agent run check:types
  bun --cwd=packages/coding-agent run build
)
```

### Install and launch

After both builds succeed, put the two executables in a **new** private directory on your persistent `PATH`. The following example uses the default Trackr install paths and port 8000. Run as your regular user, not root. Choose a trusted work directory; the example uses the current directory. Keep the database, project saves and Context archives private.

```sh
mkdir -p "$HOME/.local" &&
mkdir -m 700 "$HOME/.local/trackr-native" &&
install -m 700 "$HERDR_BIN" "$HOME/.local/trackr-native/herdr" &&
install -m 700 "$OMP_BUILD/source/packages/coding-agent/dist/omp" "$HOME/.local/trackr-native/omp" &&
export PATH="$HOME/.local/trackr-native:$HOME/.local/bin:$PATH" &&
./rust/target/release/herdr-trackr-launch install --workdir "$PWD" &&
herdr-trackr-launch check-config &&
herdr-trackr-launch
```

The installer copies the backend, dashboard and launcher to `~/.local/bin`, writes `launch.json` under the XDG config directory's `herdr-trackr/`, and installs the `/trackr` extension for new OMP processes. See `herdr-trackr-launch install --help` for other paths, `--listen` and `--herdr-session`. It doesn't copy the stdio MCP server or the clients in `agent_tools/target/release/`. Add the latter directory to `PATH` for CLI use.

Both launch modes need a systemd user manager, `systemctl`, `systemd-run`, `journalctl`, `herdr` and `omp`. Desktop launch also needs Wayland and Foot. For the ordinary source install, `herdr-trackr-launch --backend-only` expects the configured Herdr session to be running. Open `http://127.0.0.1:8000/` in a browser. Configure a provider in OMP before choosing a model for your first agent task; no credentials are included.

### HTTP, FastAPI and MCP

The [HTTP contract](trackr_fastapi/openapi.json) describes the Rust routes. For the optional Python 3.11+ forwarding adapter, run `uv run --locked trackr-fastapi --backend-url http://127.0.0.1:8000 --listen 127.0.0.1:8001` from the repository root with the Rust service already running. Python packages aren't vendored.

For **Trackr tools over MCP**, configure a trusted client's stdio server command as the absolute path to `rust/target/release/herdr-trackr-mcp` with no arguments. Set `TASK_TRACKER_API_URL` to the backend origin (default `http://127.0.0.1:8000`, no `/api` suffix). Use `tools/list` and call `list_projects` with `{}` to verify the connection. Set `TASK_TRACKER_PROJECT_ID` to a returned UUID to pin project-scoped operations instead of following the selected project. This is not an access restriction. No ALMA installation or approval registry is needed.

### Context and private companions

For [live Context](#agent-context) and `trackr-context inputs --self`, use a matching private OMP producer and a verified native owner. The public CLI or a browser session alone cannot authorize edits. Input overrides don't unlock a busy journal.

An installation can use a separate operator login or explicitly trust all processes of its non-root login. For the latter, `native_editor` in `launch.json` takes four absolute paths: executables `herdr` and `omp`, and sockets `herdr_socket` and `owner_socket`. The launcher verifies the serving processes. This doesn't migrate existing sessions.

### Complete editor bundle (Experimental)

This is an alternative **private distribution**, not a result of the public builds above. There is no public signed bundle for this candidate. A distributor must supply matching Trackr, Herdr with installation launch support, and private OMP. Obtain the installer and Ed25519 **public** key through a trusted channel independent of the archive. Keep the key outside the install root. Use a non-root Linux x86-64 login you control, Python 3.11+, `/usr/bin/openssl` with Ed25519 support, util-linux `setpriv` and the desktop prerequisites above. The editor trusts processes running as that login.

```sh
python3 tools/portable_release.py verify release.tar --trusted-key release.pub
python3 tools/portable_release.py install release.tar --trusted-key release.pub \
  --root "$HOME/.local/share/tr" --port 18126 --model 'provider/model'
```

Replace `provider/model` with the model you have configured and choose an unused local port. Run `$HOME/.local/share/tr/trackr` for the dashboard or `$HOME/.local/share/tr/trackr-herdr` for its native workspace. New agents use **Agents → `c`** to read and edit Context; **Ctrl+S** saves. Your ordinary `herdr`, its open conversations, and your global `omp` installation are not replaced or adopted.

In a pane of the installation's named Herdr session, `/trackr` opens or focuses the dashboard on that pane's workspace. It checks the live pane and durable workspace identity, not the label or current focus. This doesn't grant edit rights over independent agents.

To update this portable root, run `install` again with the newer signed archive, the same `--root` and independent `--trusted-key`. It refuses an occupied installation rather than stopping it. An older release requires `--rollback` before launch or database/save writes; the installer never restores a saved database. `python3 tools/portable_release.py uninstall --root "$HOME/.local/share/tr"` removes unchanged owned software, not the database, saves or agent history.

### Optional ALMA connection for one managed session

`trackr-mcp` is a **different program** from `herdr-trackr-mcp`. The bundle puts it on the managed agent's `PATH`, not the login `PATH`. The public client cannot connect by itself. You need the matching private OMP, a separately installed ALMA provider and an operator-approved workspace.

1. As operator, run `trackr-project list` against this installation's origin. For a ready workspace use the project `id` and **`workspace_binding.durable_id`**, never the reusable `workspace_binding.workspace_id`. Both must be nonzero UUIDs.
2. Verify the installed `mcp/mathematical-translation/server.py` and compute its SHA-256 with `sha256sum`. Create this JSON registry, substituting the canonical absolute server path, its 64 lowercase hex digits and the two UUIDs:

   ```json
   {
     "version": 1,
     "alma": {
       "server": "/opt/alma/mcp/mathematical-translation/server.py",
       "sha256": "LOWERCASE_SHA256",
       "workspaces": [{"project_id": "PROJECT_UUID", "workspace_id": "DURABLE_WORKSPACE_UUID"}]
     }
   }
   ```

3. Use only canonical absolute paths outside the project workdir and install root. Optional `alma` keys are `node` (file named `node`), `math_reference` (file) and `probe_packages` (directory). Keep the registry in a trusted directory: a regular file with one link, at most 64 KiB, owned by the backend user or root, readable by the backend and with **no** write bits (`chmod 0400` for a backend-owned file).
4. Add `--mcp-approvals /absolute/operator/registry.json` to portable `install` on first installation if the identities are already known, or on a vacant forward upgrade newer than every enrolled version. Only its path is enrolled. Reinstallation can't add or redirect it, and older generations don't inherit it. Don't hand-edit the owned `launch.json`. A directly started backend instead reads `TRACKR_MCP_APPROVALS` at startup.
5. In the approved managed **root agent's Bash tool**, run `trackr-mcp connect alma` as its own call. A verified translation returns `{"provider":"alma","tool":"translate_latex","verified":true}`. A tool listing isn't verification. A new root needs a new connection; never copy session capabilities to another shell.

## Try your first task

This example installs Trackr in a temporary home, starts the installed backend directly, creates a paused project and adds a human task titled **Review the first board**. It checks the task is `todo` and `idle`, then removes the task and project. No desktop, OMP, model credentials or existing service is needed.

<details>
<summary>Run the isolated Linux example</summary>

From the repository root after building, set `HERDR_BIN` to the absolute path of the guarded Herdr executable. Use Bash, `jq`, and `bwrap` (Bubblewrap) with unprivileged user namespaces on a merged `/usr` system with `/usr/lib64`. The example uses a disposable home, database, Herdr workspace and network. If namespace creation is denied, don't drop the sandbox flags.

```bash
bwrap --unshare-all --new-session --die-with-parent --clearenv \
  --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
  --dev /dev --proc /proc --tmpfs /tmp --chdir /tmp \
  --ro-bind "${HERDR_BIN:?Set HERDR_BIN to the patched Herdr executable}" /tools/herdr \
  --ro-bind "$PWD/rust/target/release/herdr-trackr" /tools/herdr-trackr \
  --ro-bind "$PWD/rust/target/release/herdr-trackr-launch" /tools/herdr-trackr-launch \
  --ro-bind "$PWD/rust/target/release/herdr-trackr-tui" /tools/herdr-trackr-tui \
  --ro-bind "$PWD/agent_tools/target/release/trackr-project" /tools/trackr-project \
  --ro-bind "$PWD/agent_tools/target/release/trackr-task" /tools/trackr-task \
  --ro-bind "$PWD/agent_tools/target/release/trackr-queue" /tools/trackr-queue \
  --setenv PATH /tools:/usr/bin --setenv HOME /tmp/home --setenv SHELL /bin/bash \
  --setenv TERM xterm-256color -- /bin/bash -eu -o pipefail <<'DEMO'
umask 077
export XDG_CONFIG_HOME=/tmp/config XDG_RUNTIME_DIR=/tmp/run
export HERDR_ENV=1 HERDR_SOCKET_PATH=/tmp/config/herdr/herdr.sock
export TASK_TRACKER_API_URL=http://127.0.0.1:18083
mkdir -p "$HOME" "$XDG_CONFIG_HOME/herdr" "$XDG_RUNTIME_DIR" /tmp/work /tmp/saves
/tools/herdr-trackr-launch install --database /tmp/demo.sqlite --workdir /tmp/work \
  --save-directory /tmp/saves --listen 127.0.0.1:18083
export PATH="$HOME/.local/bin:$PATH"
herdr-trackr-launch check-config
printf '[update]\nversion_check=false\nmanifest_check=false\n' > "$XDG_CONFIG_HOME/herdr/config.toml"
herdr server </dev/null >&2 & native=$!
for ((i=0; i<100; i++)); do
  [[ -S $HERDR_SOCKET_PATH ]] && break
  kill -0 "$native"; sleep 0.1
done
[[ -S $HERDR_SOCKET_PATH ]]
herdr-trackr --database /tmp/demo.sqlite --workdir /tmp/work --save-directory /tmp/saves \
  --listen 127.0.0.1:18083 </dev/null >&2 & backend=$!
for ((i=0; i<100; i++)); do
  if trackr-project list >/dev/null 2>&1; then break; fi
  kill -0 "$backend"; sleep 0.1
done
trackr-project list | jq -e '.projects == []'
project=$(trackr-project create 'First project' | jq -er 'select(.workspace_binding.status == "ready") | .id')
export TASK_TRACKER_PROJECT_ID="$project"
trackr-queue show | jq -e '.playing == false'
task=$(printf '%s\n' '{"title":"Review the first board","task_kind":"prompt_user_to_complete_task"}' |
  trackr-task create - | jq -er '.id')
trackr-task get "$task" | jq -e '
  select(.title == "Review the first board" and .task_kind == "prompt_user_to_complete_task"
         and .status == "todo" and .execution_state == "idle") |
  {title, task_kind, status, execution_state}'
trackr-task delete "$task" >/dev/null
unset TASK_TRACKER_PROJECT_ID
trackr-project delete "$project" >/dev/null
trackr-project list | jq -e '.projects == []'
kill "$backend"; wait "$backend"
kill "$native"; wait "$native" || test "$?" -eq 143
DEMO
```

</details>

## Verify a public checkout

From a clean disposable public tree, `python3 -B tools/verify_public.py --source-only` runs static checks only. For full verification use the build dependencies above, Python 3.11+, `uv`, Node 22+, `omp` with embedded Bun on `PATH`, OpenSSL and the sandbox prerequisites above. Run as a non-root user with a fresh environment outside the checkout:

```sh
UV_PROJECT_ENVIRONMENT=/absolute/path/outside/checkout uv run --locked --no-install-project python -B tools/verify_public.py
```

## License

Trackr’s source and Trackr-authored patch additions are licensed under the [MIT License](LICENSE). Copyright (c) Trackr contributors. Upstream code, dependencies and assets retain their own licenses and notices; see [NOTICE.md](NOTICE.md).
