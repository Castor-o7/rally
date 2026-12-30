//! The first-run questions (RAL-275). A stub from RAL-273: it takes the defaults.

use crate::home::Home;
use crate::settings::Settings;

/// Asks the person, starting from `current`, and saves their answers. `None`: they quit.
pub fn run(home: &Home, current: Option<Settings>) -> Result<Option<Settings>, String> {
    let settings = current.unwrap_or_default();
    settings.save(home)?;
    Ok(Some(settings))
}

/// `rally setup --yes`: the defaults, asking nothing, so it never grants a permission.
pub fn defaults(home: &Home) -> Result<Settings, String> {
    let settings = Settings::default();
    settings.save(home)?;
    Ok(settings)
}
