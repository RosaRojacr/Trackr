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
- Trackr's patched version of Herdr
- Oh My Pi (OMP)
- Credentials for your chosen model provider

Model credentials are only required for tasks assigned to AI agents.

### Building from source

From the root of the source repository:

```sh
cargo build --no-default-features --locked --offline --release --manifest-path rust/Cargo.toml
```

This repository currently contains only the README and screenshots. The application source is not yet included.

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

Trackr and its original patch additions are licensed under the MIT License. Upstream projects and dependencies retain their respective licenses. See `LICENSE` and `NOTICE.md` in the full source distribution.
