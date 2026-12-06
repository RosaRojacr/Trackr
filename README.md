# Trackr

Trackr is a local task board for work you do yourself and work you hand to coding agents. Plan a project in the browser, follow its tasks from the terminal, or script the queue from the command line. Each view uses the same Rust backend, so a task created in one is visible in the others.

## How it works

Start with a project. Add a task for yourself, or give an agent a task to execute in a Herdr workspace with OMP. A new project starts paused: adding tasks doesn't start agents. Set prerequisites when one task needs another to finish, and play the queue when you're ready.

Use the terminal UI or browser dashboard for hands-on work. For automation, the `trackr-project`, `trackr-task` and `trackr-queue` commands return JSON. Trackr also exposes HTTP and MCP interfaces. The optional FastAPI adapter forwards requests to the same backend rather than keeping a separate task store.

Open **Agents → Context** to inspect the selected agent's published task information, search it, and organize a working copy. The public companion build does not supply live model-window measurements; those remain unavailable rather than being inferred from task text.

Live context editing requires a guarded Herdr server and a compatible private OMP; the public companion alone cannot edit a running agent. An installation can use a separate operator login or explicitly trust every process of its non-root login. For the latter, the optional `native_editor` object in `launch.json` takes four absolute paths: `herdr` and `omp` name the executables; `herdr_socket` and `owner_socket` name the native server and editor sockets. The launcher verifies the serving processes. This does not migrate existing sessions or expose the editor through the browser.

Before upgrading, back up the database. Schema v2 keeps retired Workflow records offline; older backends must use a pre-upgrade backup. Project save format 13 imports older ordinary saves but rejects mixed saves containing retired work without changing the original file.

## Build from source

The source build is tested on **Linux x86_64**. You'll need a Rust toolchain that supports edition 2024, a C compiler and linker, and the `libsystemd` development files. From the repository root, build the application and command-line clients using the vendored dependencies:

```sh
cargo build --no-default-features --locked --offline --release --manifest-path rust/Cargo.toml --bins
cargo build --no-default-features --locked --offline --release --manifest-path agent_tools/Cargo.toml --bins
```

The application, terminal UI and MCP server are in `rust/target/release/`. The command-line clients are in `agent_tools/target/release/`.

Trackr uses a patched Herdr server to manage workspaces. Use **both patches** in the [Herdr build manifest](native/herdr-workspace.json); for managed agent execution, also use the [matching OMP companion](native/omp-integrated.json). Building Trackr does not install either companion.

To install and launch the terminal dashboard after building Trackr and installing the companions:

```sh
./rust/target/release/herdr-trackr-launch install --workdir "$PWD"
export PATH="$HOME/.local/bin:$PATH"
herdr-trackr-launch
```

The desktop launcher uses the systemd user manager, Wayland and Foot. `herdr-trackr-launch --backend-only` uses an already-running configured Herdr session. See `herdr-trackr-launch install --help` for custom install and launch paths. Install does not copy the separately built command-line clients.

## Try your first task

The example below creates a project, checks that its queue is paused, and adds a human task titled **Review the first board**. It prints the task's title, kind, status and execution state, then deletes the task and project. No model credentials are needed and no agent runs.

<details>
<summary>Run the isolated Linux example</summary>

From the repository root after building, set `HERDR_BIN` to the absolute path of your patched Herdr executable. You'll need Bash, `jq`, and `bwrap` with unprivileged user namespaces on a merged `/usr` system with `/usr/lib64`. The example uses a disposable home, database and network; it does not connect to an existing Trackr instance.

```bash
bwrap --unshare-all --new-session --die-with-parent --clearenv \
  --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
  --dev /dev --proc /proc --tmpfs /tmp --chdir /tmp \
  --ro-bind "${HERDR_BIN:?Set HERDR_BIN to the patched Herdr executable}" /tools/herdr \
  --ro-bind "$PWD/rust/target/release/herdr-trackr" /tools/herdr-trackr \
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
project=$(trackr-project create 'First project' | jq -er '.id')
export TASK_TRACKER_PROJECT_ID="$project"
trackr-queue show | jq -e '.playing == false'
task=$(printf '%s\n' '{"title":"Review the first board","task_kind":"prompt_user_to_complete_task"}' |
  trackr-task create - | jq -er '.id')
trackr-task get "$task" | jq -e '{title, task_kind, status, execution_state}'
trackr-task delete "$task" >/dev/null
unset TASK_TRACKER_PROJECT_ID
trackr-project delete "$project" >/dev/null
trackr-project list | jq -e '.projects == []'
kill "$backend"; wait "$backend"
kill "$native"; wait "$native"
DEMO
```

</details>

## Where to run Trackr

Use a trusted single-user machine. The Rust and FastAPI HTTP listeners are **not authenticated**. Binding to loopback keeps remote hosts out, but other local users can still reach the API and act with the backend owner's permissions. Do not expose it through a public proxy.

## License

Trackr’s source and Trackr-authored patch additions are licensed under the [MIT License](LICENSE). Copyright (c) Trackr contributors. Upstream code, dependencies and assets retain their own licenses and notices; see [NOTICE.md](NOTICE.md).

## Screenshots

![Trackr Graph view](assets/screenshots/trackr-graph.png)

![Trackr Kanban view](assets/screenshots/trackr-kanban.png)
