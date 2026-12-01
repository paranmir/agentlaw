//! Typed command execution. Resource acquisition starts at this boundary.

use super::{
    commands::{
        Command, HelpFormat, McpCommand, ProjectCommand, SupportCommand, UpdateArgs, UpdateCommand,
    },
    general, help, input, procedure, share, sync,
};
use agentlaw_app::{config, frontend::RuntimeBackend, Backend};
use agentlaw_contracts::{DomainError, Result};
use serde_json::Value;
use std::io;

pub(crate) fn execute(command: Command) -> Result<Option<Value>> {
    let value = match command {
        Command::Help(args) => {
            let information = match (args.path.is_empty(), args.format) {
                (true, None | Some(HelpFormat::Json)) => help::root_json(),
                (_, None | Some(HelpFormat::Text)) => help::text(&args.path)?,
                (false, Some(HelpFormat::Json)) => help::describe(&args.path)?,
            };
            println!("{information}");
            return Ok(None);
        }
        Command::Describe(args) => {
            println!("{}", help::describe(&args.path)?);
            return Ok(None);
        }
        Command::Schema => agentlaw_app::schema(),
        Command::Call(_) => {
            let request = agentlaw_contracts::parse_request(&input::read_stdin()?)?;
            let state = config::state_root()?;
            agentlaw_app::update::managed::check_frontend_start(&state)?;
            RuntimeBackend::new(state, false)?.call_with_control(request, cli_control())?
        }
        Command::Mcp {
            command: McpCommand::Serve(args),
        } => {
            if !args.stdio {
                return Err(DomainError::new(
                    "invalid_arguments",
                    "MCP serving requires --stdio.",
                ));
            }
            let state = config::state_root()?;
            agentlaw_app::update::managed::check_frontend_start(&state)?;
            let backend = RuntimeBackend::new(state.clone(), true)?;
            let advisor = agentlaw_app::update::Advisor::new(state);
            agentlaw_app::transport::serve_with_advisor(
                io::BufReader::new(io::stdin()),
                io::stdout(),
                backend,
                Some(advisor),
            )?;
            return Ok(None);
        }
        Command::Update(args) => update(args)?,
        Command::Support {
            command: SupportCommand::Star(args),
        } => agentlaw_app::update::support::star(args.ask_again)?,
        Command::Install(args) => general::install(args)?,
        Command::Doctor(args) => {
            let mode = if args.audit {
                agentlaw_app::diagnostics::DoctorMode::Audit
            } else {
                agentlaw_app::diagnostics::DoctorMode::Health
            };
            if args.audit {
                general::with_admin_progress(|control| {
                    agentlaw_app::diagnostics::doctor_with_control(
                        &config::state_root()?,
                        mode,
                        control,
                    )
                })?
            } else {
                agentlaw_app::diagnostics::doctor(&config::state_root()?, mode)?
            }
        }
        Command::Repair => {
            general::runtime_admin(agentlaw_runtime::protocol::AdminCommand::Repair)?
        }
        Command::Config { command } => general::config(command)?,
        Command::Machine { command } => general::machine(command)?,
        Command::History { command } => general::history(command)?,
        Command::Store { command } => general::store(command)?,
        Command::Project { command } => project(command)?,
        Command::LearnedProcedure { command } => return procedure::execute(command),
        Command::Continuity { command } => general::continuity(command)?,
        Command::Sync { command } => sync::execute(command)?,
        Command::Share { command } => share::execute(command)?,
        Command::ModelChild => {
            agentlaw_worker::run_model_child().map_err(|_| {
                DomainError::new("model_child_failed", "The private model child failed.")
            })?;
            return Ok(None);
        }
    };
    Ok(Some(value))
}

fn project(command: ProjectCommand) -> Result<Value> {
    use agentlaw_runtime::protocol::AdminCommand;
    general::runtime_admin(match command {
        ProjectCommand::List => AdminCommand::ProjectList,
        ProjectCommand::Update(args) => AdminCommand::ProjectUpdate {
            project_id: args.id,
            name: args.name,
            description: args.description,
        },
        ProjectCommand::Archive(args) => AdminCommand::ProjectArchive {
            project_id: args.id,
            confirm: args.confirm,
        },
        ProjectCommand::Merge(args) => AdminCommand::ProjectMerge {
            source: args.source,
            target: args.target,
            confirm: args.confirm,
        },
    })
}

fn update(args: UpdateArgs) -> Result<Value> {
    match (args.confirm_update, args.command) {
        (Some(plan), None) => agentlaw_app::update::managed::prepare(&plan),
        (None, None) => agentlaw_app::update::managed::preview(),
        (None, Some(UpdateCommand::Check)) => Ok(agentlaw_app::update::check()),
        (None, Some(UpdateCommand::Status(args))) => match args.root {
            Some(root) => agentlaw_app::update::managed::status_with_root(&args.plan_id, &root),
            None => agentlaw_app::update::managed::status(&args.plan_id),
        },
        (None, Some(UpdateCommand::Apply(args))) => {
            agentlaw_app::update::managed::apply(&args.plan_id, &args.root)
        }
        (Some(_), Some(_)) => Err(DomainError::new(
            "invalid_arguments",
            "Update preparation cannot be combined with a subcommand.",
        )),
    }
}

pub(super) fn cli_control() -> agentlaw_flows::RequestControl {
    let last = std::sync::Mutex::new(String::new());
    agentlaw_flows::RequestControl::new(
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        move |phase| {
            // stderr is progress only; stdout remains the command's result.
            let Ok(mut previous) = last.lock() else {
                return;
            };
            if previous.as_str() == phase {
                return;
            }
            *previous = phase.into();
            eprintln!("agentlaw: {phase}");
        },
    )
}
