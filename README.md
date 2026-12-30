# Trackr

**Terminal UI-based agentic visualization and orchestration**

Trackr is a project-level coordination layer for Oh My Pi (OMP) and Herdr. Instead of managing every agent through a separate conversation, you can organize a project into tasks, assign work to agents or yourself, and control when dependent work is ready to run.

The terminal interface, browser dashboard and command-line tools share a local Rust backend. You can move between them without losing the state of your project.

![Trackr Graph view](assets/screenshots/trackr-graph.png)

![Trackr Kanban view](assets/screenshots/trackr-kanban.png)

## Orchestrate your agents

Break a project into tasks with explicit prerequisites. Assign work to an OMP agent, or reserve a task for yourself.

- **Task dependencies:** Define what needs to finish before downstream work becomes eligible to run.
- **Execution control:** Start and pause project queues. New projects begin paused, giving you time to configure work before admitting ready tasks.
- **Human-in-the-loop workflows:** Mix agent-backed tasks with human tasks such as reviewing a result, making a decision or completing work manually.
- **Project workspaces:** Each project is associated with a Herdr workspace.
- **Project persistence:** Save projects and load them into new, paused workspaces.

Trackr can provision an agent before the queue starts; pausing the queue controls admission of work, not the existence of agent processes.

## Inspect agent context

Trackr's Context interface provides a way to examine the information an agent is working with.

![Trackr Context Inspector in Breakdown View](assets/screenshots/trackr-context.png)

Open **Agents → Context** in the terminal interface to explore:

- **Breakdown View:** Inspect instructions, messages and tool outputs by category.
- **Chronological View:** Follow the conversation in order.
- **Entry inspection:** Read individual context entries and their metadata.

The screenshot shows the experimental live Context Inspector, including model-window utilization and loaded instruction files. Live context measurements and editing future inputs require compatible private companions. The public build supports searching published task information and organizing a working copy.

Editing future inputs changes the next request, rather than rewriting an agent's loaded context or the original source file.

### Automate with Trackr

The command-line clients return JSON, making them suitable for scripts and agent-driven workflows.

```sh
trackr-project list
trackr-project create 'My project'
trackr-queue show
```

The MCP server, `herdr-trackr-mcp`, exposes Trackr's own tools. See the [HTTP API contract](trackr_fastapi/openapi.json) and the [integration guide](TRACKR-TECHNICAL-GUIDE.md#http-fastapi-and-mcp) for configuration.

## Getting started

Trackr currently targets **Linux x86-64**. The core application is written in Rust and includes SQLite and the browser dashboard.

The public source installation requires compatible patched builds of Herdr and OMP for the full managed-agent workflow. A human-task-only example can be run without OMP or model credentials.

1. Follow the [build guide](TRACKR-TECHNICAL-GUIDE.md#build-from-source) to compile Trackr and its native companions.
2. Follow the [installation and launch instructions](TRACKR-TECHNICAL-GUIDE.md#install-and-launch).
3. Open the dashboard at `http://127.0.0.1:8000/`, or use the terminal interface.
4. Create a project, add a human task or configure an OMP model and create an agent-backed task.

For a credentials-free smoke test, see [Try your first task](TRACKR-TECHNICAL-GUIDE.md#try-your-first-task).

Trackr is intended for trusted single-user installations. Its local HTTP services are not authenticated; do not expose them to the public internet or an untrusted network.

## Documentation

- [Build from source](TRACKR-TECHNICAL-GUIDE.md#build-from-source)
- [HTTP, FastAPI and MCP](TRACKR-TECHNICAL-GUIDE.md#http-fastapi-and-mcp)
- [Live Context and private companions](TRACKR-TECHNICAL-GUIDE.md#context-and-private-companions)
- [Experimental editor distribution](TRACKR-TECHNICAL-GUIDE.md#complete-editor-bundle-experimental)
- [ALMA connection](TRACKR-TECHNICAL-GUIDE.md#optional-alma-connection-for-one-managed-session)
- [Upgrading and loading projects](TRACKR-TECHNICAL-GUIDE.md#upgrading-and-loading-projects)
- [Verifying a public checkout](TRACKR-TECHNICAL-GUIDE.md#verify-a-public-checkout)

## License

Trackr's source and Trackr-authored patch additions are licensed under the [MIT License](LICENSE). Upstream code, dependencies and assets retain their own licenses and notices; see [NOTICE.md](NOTICE.md).
