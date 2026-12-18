use anyhow::Result;

use conductor_core::web_token;

use crate::commands::WebCommands;

/// `conductor web …`. Only the token goes to stdout, so `$(conductor web token)` captures it;
/// notes go to stderr. The token is never logged.
pub fn handle_web(command: WebCommands) -> Result<()> {
    match command {
        WebCommands::Token { rotate } => {
            let path = web_token::token_path();
            let token = if rotate {
                let token = web_token::rotate(&path)?;
                eprintln!(
                    "Wrote a new token to {}. Restart conductor-web to use it.",
                    path.display()
                );
                token
            } else {
                let (token, created) = web_token::get_or_create(&path)?;
                if created {
                    eprintln!(
                        "Created {} (mode 0600). Restart conductor-web to require it.",
                        path.display()
                    );
                }
                token
            };
            let env_set = std::env::var_os(web_token::ENV_VAR)
                .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
            if env_set {
                eprintln!(
                    "warning: {} is set; conductor-web uses it instead of {}.",
                    web_token::ENV_VAR,
                    path.display()
                );
            }
            println!("{token}");
        }
    }
    Ok(())
}
