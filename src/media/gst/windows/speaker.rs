//! How long the default output takes until a sample is heard (see the Linux
//! version). Not known on Windows yet: no delay.

use std::time::Duration;

pub struct OutputDelay;

impl OutputDelay {
    pub fn of_default_output() -> Self {
        Self
    }

    pub fn none() -> Self {
        Self
    }

    pub fn get(&self) -> Duration {
        Duration::ZERO
    }
}
