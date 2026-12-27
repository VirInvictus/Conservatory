//! The `config` verbs.

use anyhow::Result;

use crate::args::ConfigAction;

/// The `config` verb (Phase 10a): inspect or initialize `config.toml`. File IO
/// only, no worker or DB; the headless surface for the core config module.
pub(crate) fn config_cmd(action: ConfigAction) -> Result<()> {
    let path = conservatory_core::config::config_path();
    match action {
        ConfigAction::Path => {
            println!("{}", path.display());
        }
        ConfigAction::Show => {
            let config = conservatory_core::config::load(&path)?;
            print!("{}", conservatory_core::config::to_toml_string(&config)?);
        }
        ConfigAction::Init => {
            if path.exists() {
                println!("config already exists at {}", path.display());
            } else {
                conservatory_core::config::save(&path, &conservatory_core::Config::default())?;
                println!("wrote default config to {}", path.display());
            }
        }
    }
    Ok(())
}
