mod cli;

use agentlaw_contracts::DomainError;
use std::ffi::{OsStr, OsString};

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == OsStr::new("runtime-host") {
        let state = match std::env::var_os("AGENTLAW_HOME") {
            Some(state) => std::path::PathBuf::from(state),
            None => std::process::exit(1),
        };
        let executable = match std::env::current_exe() {
            Ok(path) => path,
            Err(_) => std::process::exit(1),
        };
        let gate_state = state.clone();
        let assets_state = state.clone();
        let assets = std::sync::Arc::new(move || {
            agentlaw_app::installed::model_assets(&assets_state).map_err(|error| error.to_string())
        });
        let installation_build = match agentlaw_runtime::installation::build_identity(&executable) {
            Ok(build) => build,
            Err(_) => std::process::exit(1),
        };
        let deps = agentlaw_runtime::ports::HostDeps {
            state,
            executable,
            assets,
            installation_build,
            start_gate: std::sync::Arc::new(move || {
                agentlaw_runtime::installation::gate::check_start(&gate_state)
            }),
        };
        let code = match agentlaw_runtime::host::run(deps) {
            Ok(agentlaw_runtime::host::RunExit::Stopped) => 0,
            Ok(agentlaw_runtime::host::RunExit::AlreadyOwned) => 3,
            Ok(agentlaw_runtime::host::RunExit::StartBlocked(_)) => 4,
            Err(_) => 1,
        };
        std::process::exit(code);
    }
    let errors = ErrorPolicy::for_args(&args);
    let parsed = match cli::parse(args) {
        Ok(parsed) => parsed,
        Err(error) => errors.report(&error),
    };
    match parsed {
        cli::Parsed::Information(information) => println!("{information}"),
        cli::Parsed::Execute(command) => {
            let errors = ErrorPolicy::for_command(&command);
            let project = matches!(&command, cli::Command::Project { .. });
            match cli::execute(command) {
                Ok(Some(value)) if project => write_project_result(&value),
                Ok(Some(value)) => println!("{value}"),
                Ok(None) => {}
                Err(error) => errors.report(&error),
            }
        }
    }
}

fn write_project_result(value: &serde_json::Value) {
    use std::io::{self, Write};
    let mut output = io::stdout().lock();
    if writeln!(output, "{value}")
        .and_then(|()| output.flush())
        .is_err()
    {
        let _ = writeln!(
            io::stderr().lock(),
            "The project result could not be delivered. Run agentlaw project list to check the store."
        );
        std::process::exit(1);
    }
}

/// Original argv only chooses legacy reporting for a rejected command;
/// successfully parsed transports select their policy from the typed command.
#[derive(Debug, PartialEq, Eq)]
enum ErrorPolicy {
    Stdout,
    Stderr,
    ModelChild,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_commands_keep_legacy_error_streams() {
        for (args, expected) in [
            (vec!["mcp", "serve", "--stdio"], ErrorPolicy::Stderr),
            (vec!["mcp", "serve"], ErrorPolicy::Stdout),
            (
                vec!["mcp", "serve", "--stdio", "extra"],
                ErrorPolicy::Stdout,
            ),
            (vec!["model-child"], ErrorPolicy::ModelChild),
            (vec!["model-child", "extra"], ErrorPolicy::Stdout),
            (
                vec!["learned-procedure", "search", "--bad"],
                ErrorPolicy::Stderr,
            ),
            (
                vec!["learned-procedure", "list", "--bad"],
                ErrorPolicy::Stderr,
            ),
            (vec!["learned-procedure", "unknown"], ErrorPolicy::Stdout),
        ] {
            let args: Vec<_> = args.into_iter().map(OsString::from).collect();
            assert_eq!(ErrorPolicy::for_args(&args), expected);
        }
    }
}

impl ErrorPolicy {
    fn for_args(args: &[OsString]) -> Self {
        let first = args.first().map(OsString::as_os_str);
        let second = args.get(1).map(OsString::as_os_str);
        if args.len() == 1 && first == Some(OsStr::new("model-child")) {
            return Self::ModelChild;
        }
        if args.len() == 3
            && first == Some(OsStr::new("mcp"))
            && second == Some(OsStr::new("serve"))
            && args[2] == OsStr::new("--stdio")
        {
            return Self::Stderr;
        }
        match (first, second) {
            (Some(first), Some(second))
                if first == OsStr::new("learned-procedure")
                    && (second == OsStr::new("list") || second == OsStr::new("search")) =>
            {
                Self::Stderr
            }
            _ => Self::Stdout,
        }
    }

    fn for_command(command: &cli::Command) -> Self {
        match command {
            cli::Command::ModelChild => Self::ModelChild,
            cli::Command::Mcp { .. } | cli::Command::LearnedProcedure { .. } => Self::Stderr,
            _ => Self::Stdout,
        }
    }

    fn report(self, error: &DomainError) -> ! {
        let code = match self {
            Self::Stdout
                if error
                    .diagnostic::<agentlaw_contracts::AuditFailureDetails>()
                    .is_some() =>
            {
                eprintln!("{}", agentlaw_app::error_payload(error));
                agentlaw_app::exit_code(error)
            }
            Self::Stdout => {
                println!("{}", agentlaw_app::error_payload(error));
                agentlaw_app::exit_code(error)
            }
            Self::Stderr => {
                eprintln!("{}", agentlaw_app::error_payload(error));
                agentlaw_app::exit_code(error)
            }
            Self::ModelChild => {
                eprintln!("agentlaw: private model child failed; consult the runtime diagnostic");
                1
            }
        };
        std::process::exit(code)
    }
}
