# Trackr

Trackr is a Linux terminal-based task management and agent orchestration tool built on Herdr and Oh My Pi (OMP). It allows you to manage your own tasks alongside those of multiple AI agents and build workflows with dependencies, conditional branches, feedback loops, and human input.

Each project has two views: a Kanban board and an interactive graph.

## Graph view

![Trackr Graph view](assets/screenshots/trackr-graph.png)

The Graph view allows you to build workflows across multiple agents. Each agent has its own colored lane, and connections between tasks determine the order and conditions under which they execute.

- Assign individual models to agents.
- Run multiple agents in parallel.
- Define dependencies between tasks across different agents.
- Break larger tasks into phases and checklists.
- Create loops with termination conditions, iteration limits, and time limits.
- Create conditional branches based on agent evaluations or human decisions.
- Pan, zoom, and change the orientation of the graph.

## Kanban view

![Trackr Kanban view](assets/screenshots/trackr-kanban.png)

The Kanban view displays an individual agent's tasks across three columns: To do, Doing, and Done. Tasks can be expanded to view their checklists and execution settings.

The Graph and Kanban views share the same underlying tasks. Changes made in either view are reflected in the other.

## Agent orchestration

Each agent has its own model, task queue, and Herdr session. Tasks are processed in FIFO order, subject to the dependencies and conditions defined in the graph. Agents with independent tasks can run concurrently.

Projects and individual agents can be paused and resumed separately. New projects start paused, allowing you to construct an entire workflow before executing it. Creating an agent initializes its runtime without sending a prompt.

Human decisions can be incorporated into the graph wherever a workflow requires user input or approval.

## Architecture

Trackr is written in Rust and built on top of two existing projects:

- **Herdr:** Terminal workspaces and agent session management.
- **Oh My Pi (OMP):** The underlying agent runtime.

Trackr handles task management, scheduling, dependencies, and coordination between agents. The terminal interface and browser dashboard share the same Rust backend.

## Getting started

### Requirements

- Linux x86_64
- A Rust toolchain supporting edition 2024
- A C compiler and linker
- `libsystemd` development libraries
- Trackr's patched versions of Herdr and Oh My Pi (OMP), built separately as described below
- A running systemd user manager; desktop launch additionally requires Wayland and `foot`
- Credentials for your chosen model provider

Model credentials are only required for tasks assigned to AI agents.

### Building from source

This repository includes the application source, command-line clients, vendored Rust dependencies, and companion patches—not prebuilt executables, model credentials, or runtime data. From the repository root, build both Rust crates with one Cargo job:

```sh
cargo build --no-default-features --locked --offline --release --jobs 1 --manifest-path rust/Cargo.toml --bins
cargo build --no-default-features --locked --offline --release --jobs 1 --manifest-path agent_tools/Cargo.toml --bins
```

With Cargo's default target directories, the application binaries (including `herdr-trackr`, `herdr-trackr-tui`, and `herdr-trackr-launch`) are in `rust/target/release/`; command-line clients are in `agent_tools/target/release/`. Run these commands from the repository root so Cargo uses the included `.cargo/config.toml` and `vendor/`. Private tooling is excluded; keep `--no-default-features`.

### Patched companions

Building Trackr does not build or install Herdr or OMP. Stock upstream binaries are not substitutes for the patched companions. Prepare their source trees **outside this repository** so they do not inherit Trackr's vendored Cargo configuration. Companion dependencies require network access on a fresh machine; the offline commands above apply only to Trackr.

- **Herdr:** Follow [native/herdr-workspace.json](native/herdr-workspace.json). Download its `base_source` archive for **v0.8.0**, verify `base_archive_bytes` and `base_archive_sha256`, and extract it. In the extracted root, apply **`native/herdr-workspace.patch` first, then `native/herdr-native-guards.patch`**. Use absolute patch paths with `patch --batch --forward --fuzz=0 -p1 -i /absolute/path/to/patch`. Use Rust **1.96.1**, Zig **0.15.2** (`ZIG` set to its absolute executable path), and the manifest's host prerequisites. Build there with `cargo +1.96.1 build --locked --release --jobs 1 --manifest-path Cargo.toml`; the default output is `target/release/herdr`.
- **OMP:** Follow [native/omp-integrated.json](native/omp-integrated.json). Clone its `base_source` (`https://github.com/can1357/oh-my-pi.git`) and check out **`276169d5168bbbb8196ca090661296fb5a23721a`** (v18.22.1). Apply **only `native/omp-integrated-18.22.1.patch`**, once, with the same zero-fuzz patch command. This consolidated patch replaces the older separate OMP patches; do not stack them. Use Bun **1.4.4**. In that checkout, run `bun install --frozen-lockfile --ignore-scripts`, prepare the native addon, then run `bun --cwd=packages/coding-agent run gen:rpc` and `bun --cwd=packages/coding-agent run build`. The default standalone output is `packages/coding-agent/dist/omp`.

For OMP's native addon prerequisites and source-build procedure, see the pinned upstream [development instructions](https://github.com/can1357/oh-my-pi/blob/276169d5168bbbb8196ca090661296fb5a23721a/README.md#development) and [native build runbook](https://github.com/can1357/oh-my-pi/blob/276169d5168bbbb8196ca090661296fb5a23721a/docs/natives-build-release-debugging.md#local-development) (`bun run build:native` builds the host addon). The OMP companion manifest's recorded verification used version-matched **prebuilt upstream native addons**, with URLs and hashes under `official_native_inputs`; it did **not** validate compiling that addon from source. Those binaries are not bundled here, and the recorded companion checks are not a guarantee of a fully source-built, end-to-end installation.

Install the resulting patched `herdr` and `omp` executables into a directory on your `PATH` (for example, `~/.local/bin`). `TRACKR_OMP_BIN` may instead select an absolute executable path for OMP.

### Install and launch

After building Trackr and installing both companions, run from the repository root:

```sh
./rust/target/release/herdr-trackr-launch install --workdir "$PWD"
export PATH="$HOME/.local/bin:$PATH"
herdr-trackr-launch
```

The installer copies the three application binaries to `~/.local/bin`, writes the launch configuration to `$XDG_CONFIG_HOME/herdr-trackr/launch.json` (default `~/.config/herdr-trackr/launch.json`), and installs the OMP `/trackr` extension under `$PI_CODING_AGENT_DIR` (default `~/.omp/agent`). Restart OMP to load the extension. It does not install the separate command-line clients; run them from `agent_tools/target/release/` or add that directory to `PATH`.

Use `herdr-trackr-launch install --help` for custom `--bin-dir`, `--agent-dir`, `--database`, `--workdir`, `--save-directory`, and `--herdr-session` options. To select a different launch configuration, use `herdr-trackr-launch --config /absolute/path/to/launch.json install` and the same `--config` when launching.

Desktop launch uses `foot` and systemd user services. For backend-only operation, use `herdr-trackr-launch --backend-only`; the configured Herdr session must already be running, and the systemd user manager is still required.

### Usage

1. Create a project.
2. Add agents and select their models.
3. Create tasks and assign them to yourself or an agent.
4. Connect tasks in the Graph view wherever dependencies, conditions, or loops are needed.
5. Play the project to begin execution.

You can inspect progress, pause agents, and manage tasks as the project runs.

## Security

Trackr is designed for local use on a trusted, single-user machine. Its HTTP interfaces are unauthenticated and should remain bound to loopback. Other users on the same machine may still be able to access the backend.

## License

Trackr and its original patch additions are licensed under the [MIT License](LICENSE). Upstream projects and dependencies retain their respective licenses. See [NOTICE.md](NOTICE.md).
