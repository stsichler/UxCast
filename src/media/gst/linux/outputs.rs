//! Refresh rates of the screens on Wayland.

use anyhow::Result;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

/// Refresh rates found so far, in Hz.
struct Rates(Vec<f64>);

impl Dispatch<WlOutput, ()> for Rates {
    fn event(
        rates: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode {
            flags: WEnum::Value(flags),
            refresh,
            ..
        } = event
            && flags.contains(wl_output::Mode::Current)
        {
            rates.0.push(f64::from(refresh) / 1e3);
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Rates {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Refresh rates of all screens in Hz.
pub fn refresh_rates() -> Result<Vec<f64>> {
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<Rates>(&connection)?;
    let handle = queue.handle();
    let registry = globals.registry();
    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            registry.bind::<WlOutput, _, _>(global.name, 1, &handle, ());
        }
    }
    let mut rates = Rates(Vec::new());
    queue.roundtrip(&mut rates)?;
    Ok(rates.0)
}
