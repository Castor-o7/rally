//! Rally's background parts: Postgres, the ledger's service, the viewer and Marshal (RAL-274).
//! A stub from RAL-273, so that everyone compiles against the same names.

use std::path::PathBuf;

use crate::home::Home;

/// What is running, once [`start`] has it all answering.
#[derive(Clone, Debug, Default)]
pub struct Parts {
    /// The viewer's address, for the person to open.
    pub viewer: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PartHealth {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// What one agent needs to reach this Rally and this Marshal, and no other.
#[derive(Clone, Debug, Default)]
pub struct Wiring {
    pub env: Vec<(String, String)>,
    pub mcp_config: Option<PathBuf>,
    pub settings: Option<PathBuf>,
}

/// Starts what isn't running, and returns once every part answers. Safe to repeat.
pub fn start(_home: &Home) -> Result<Parts, String> {
    Ok(Parts::default())
}

/// How each part is, quickly, starting nothing.
pub fn health(_home: &Home) -> Vec<PartHealth> {
    Vec::new()
}

/// Stops only what [`start`] started. Every record stays.
pub fn stop(_home: &Home) -> Result<(), String> {
    Ok(())
}

pub fn restart(_home: &Home, part: &str) -> Result<(), String> {
    Err(format!("there's no part called {part:?} yet"))
}

/// For the agent called `who`: `watchman`, `lamplighter` or `team-1`.
pub fn wiring(_home: &Home, who: &str) -> Result<Wiring, String> {
    Ok(Wiring {
        env: vec![
            ("RALLY_NAME".to_owned(), who.to_owned()),
            ("RALLY_TEAM".to_owned(), who.to_owned()),
        ],
        ..Wiring::default()
    })
}
