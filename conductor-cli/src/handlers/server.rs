use anyhow::{bail, Result};

use conductor_core::config::conductor_dir;
use conductor_core::server_token;

use crate::commands::{Commands, DevCommands, ServerCommands};

/// `conductor server …`.
pub fn handle_server(command: ServerCommands) -> Result<()> {
    match command {
        ServerCommands::Run { allow_plain_http } => {
            conductor_server::server::run(conductor_server::server::Options { allow_plain_http })
        }
        ServerCommands::Token { rotate } => print_token(rotate),
    }
}

/// Only the token goes to stdout, so `$(conductor server token)` captures it; notes go to stderr.
/// The token is never logged.
fn print_token(rotate: bool) -> Result<()> {
    server_token::refuse_old_env(std::env::var_os(server_token::OLD_ENV_VAR))?;
    let file = server_token::resolve_file(conductor_dir())?;
    if let Some(warning) = &file.warning {
        eprintln!("warning: {warning}");
    }
    let path = file.path;
    let token = if rotate {
        let token = server_token::rotate(&path)?;
        eprintln!(
            "Wrote a new token to {}. Restart the server to use it.",
            path.display()
        );
        token
    } else {
        let (token, created) = server_token::get_or_create(&path)?;
        if created {
            eprintln!(
                "Created {} (mode 0600). Restart the server to require it.",
                path.display()
            );
        }
        token
    };
    let env_set = std::env::var_os(server_token::ENV_VAR)
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    if env_set {
        eprintln!(
            "warning: {} is set; the server uses it instead of {}.",
            server_token::ENV_VAR,
            path.display()
        );
    }
    println!("{token}");
    Ok(())
}

/// Fail for a command or option that went when the server moved into `conductor`, naming the new
/// one.
pub fn refuse_old_names(command: &Commands) -> Result<()> {
    match command {
        Commands::Web { .. } => bail!(
            "`conductor web` is now `conductor server`: `conductor server token` prints the \
             token, and `conductor server run` starts the server"
        ),
        Commands::Dev {
            command: DevCommands::Reinstall { web: true, .. },
        } => bail!(
            "`--web` was removed: the CLI install covers the server (`conductor server run`). \
             Run `conductor dev reinstall` without it"
        ),
        _ => Ok(()),
    }
}
