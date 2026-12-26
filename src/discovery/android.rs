//! Android: the app will search, with the system's `NsdManager` (Java only).

use std::time::Duration;

use anyhow::{Result, bail};

use super::Service;

pub fn browse(_: Duration, _: impl FnMut(Service) -> bool) -> Result<()> {
    bail!("cannot search for receivers on Android yet, use HOST:PORT")
}
