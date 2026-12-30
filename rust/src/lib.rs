pub mod api;
mod api_routes;
pub mod completion_checks;
pub mod context_client;
pub mod execution_support;
pub mod executor;
pub mod herdr;
pub mod idle_inhibit;
pub mod inspection;
pub mod install;
mod interaction_migration;
pub mod launcher;
pub mod maintenance;
pub mod mcp;
pub mod model_catalog;
mod native_launch;
mod native_sources;
mod native_tasks;
#[cfg(feature = "openapi")]
pub mod openapi;
pub mod presence;
mod process;
pub mod project_binding;
pub mod project_saves;
pub mod questions;
pub mod queue;
mod resources;
#[cfg(feature = "private-review")]
pub mod review_dashboard;
pub mod routing;
pub mod routing_code;
pub mod screenshots;
pub mod store;
mod supervision;
pub mod task_images;
mod todo_migration;
pub mod todos;
pub(crate) mod todos_archive;
#[cfg(feature = "private-review")]
pub mod trace_control;
#[cfg(feature = "private-review")]
pub mod trace_evidence;
#[cfg(feature = "private-review")]
pub mod trace_runtime;
pub mod types;
pub mod usage;
pub mod watchdog;
pub mod window_control;
mod workspace_receipt;

pub use process::set_process_name;
pub use process::{handle_command_guard, retain_command_database_lock};
pub use types::{UserMode, UserPresence};
