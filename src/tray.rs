//! Icon in the desktop's panel while streaming, with a menu to stop.
//!
//! Uses the StatusNotifierItem and dbusmenu D-Bus protocols, which most
//! desktops and panels support on X11 and Wayland. Without such a panel
//! nothing happens.

use std::collections::HashMap;

use futures_util::StreamExt;
use zbus::fdo::{DBusProxy, Error::InvalidArgs};
use zbus::zvariant::{ObjectPath, OwnedValue, Str, Structure, Value};
use zbus::{block_on, connection, interface};

use crate::media::is_wayland_session;

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
/// The path libappindicator uses. Cinnamon and MATE open the menu on a left
/// click only for such items (they ignore `ItemIsMenu`).
const ITEM_PATH: &str = "/org/ayatana/NotificationItem/uxcast";
const MENU_PATH: &str = "/MenuBar";

/// Show the icon until the process ends. `stop` is called when the user
/// chooses to stop.
pub fn show(receiver: &str, stop: fn()) {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if has_own_icon(is_wayland_session(), &desktop) {
        return;
    }
    let title = format!("UxCast: streaming to {receiver}");
    std::thread::spawn(move || {
        // No session bus or no panel: streaming works without the icon
        let _ = block_on(serve(title, stop));
    });
}

/// Whether the desktop itself shows an icon for the screen cast. Only
/// screen casts through the portal (Wayland) are known to the desktop.
fn has_own_icon(wayland: bool, desktop: &str) -> bool {
    wayland && desktop.split(':').any(|d| d == "GNOME" || d == "KDE")
}

async fn serve(title: String, stop: fn()) -> zbus::Result<()> {
    let item = Item {
        title: title.clone(),
        icon: [16, 22, 24, 32, 48, 64].map(icon).into(),
    };
    let connection = connection::Builder::session()?
        .serve_at(ITEM_PATH, item)?
        .serve_at(MENU_PATH, Menu { title, stop })?
        .build()
        .await?;
    let register = async || {
        // Fails without a panel; one may still appear
        let _ = connection
            .call_method(
                Some(WATCHER),
                "/StatusNotifierWatcher",
                Some(WATCHER),
                "RegisterStatusNotifierItem",
                &ITEM_PATH,
            )
            .await;
    };
    let bus = DBusProxy::new(&connection).await?;
    let mut changes = bus
        .receive_name_owner_changed_with_args(&[(0, WATCHER)])
        .await?;
    register().await;
    // The panel was (re)started
    while let Some(change) = changes.next().await {
        if change.args()?.new_owner().is_some() {
            register().await;
        }
    }
    Ok(())
}

/// Width, height, ARGB pixels (big endian).
type Pixmap = (i32, i32, Vec<u8>);

struct Item {
    title: String,
    icon: Vec<Pixmap>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "uxcast"
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        &self.title
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    /// For icon themes; panels use our pixmap if the theme has no such icon.
    #[zbus(property)]
    fn icon_name(&self) -> &str {
        "uxcast-tray"
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        self.icon.clone()
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(MENU_PATH)
    }
}

/// The usual sign for casting (a screen with radio waves), white on the orange
/// GNOME uses for screen sharing; visible on light and dark panels. Based on
/// `screen-shared-symbolic` from the Adwaita icon theme by the GNOME Project
/// (LGPL-3.0 or CC-BY-SA), <https://www.gnome.org>.
fn icon(size: i32) -> Pixmap {
    const ORANGE: [u8; 3] = [0xff, 0x78, 0x00];
    const SAMPLES: i32 = 4;
    // Coordinates on a 24x24 grid
    let rounded = |x: f32, y: f32, [l, t, r, b]: [f32; 4], radius: f32| {
        let dx = (l + radius - x).max(x - r + radius).max(0.0);
        let dy = (t + radius - y).max(y - b + radius).max(0.0);
        dx.hypot(dy) <= radius
    };
    let background = |x, y| f32::from(rounded(x, y, [0.0, 0.0, 24.0, 24.0], 5.0));
    // Opacity of the white parts
    let symbol = |x: f32, y: f32| {
        let dot = |cx: f32, cy: f32| (x - cx).hypot(y - cy) <= 1.0;
        // The waves start in the lower left corner, where the frame is open
        let distance = (x - 5.0).hypot(y - 18.0);
        let wave = |radius: f32| {
            let arc = x >= 5.0 && y <= 18.0 && (distance - radius).abs() <= 1.0;
            arc || dot(5.0, 18.0 - radius) || dot(5.0 + radius, 18.0)
        };
        let frame = rounded(x, y, [5.0, 5.0, 20.0, 18.0], 3.0)
            && !rounded(x, y, [7.0, 7.0, 18.0, 16.0], 1.0)
            && (x >= 14.0 || y <= 9.0);
        if frame || dot(6.0, 9.0) || dot(14.0, 17.0) || dot(5.0, 18.0) || wave(3.0) || wave(6.0) {
            1.0
        } else if rounded(x, y, [8.0, 8.0, 17.0, 15.0], 0.5) && distance >= 8.2 {
            0.35
        } else {
            0.0
        }
    };
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let at = |p: i32, s: i32| {
                (p as f32 + (s as f32 + 0.5) / SAMPLES as f32) * 24.0 / size as f32
            };
            let average = |part: &dyn Fn(f32, f32) -> f32| {
                let samples = 0..SAMPLES * SAMPLES;
                let sum: f32 = samples
                    .map(|s| part(at(x, s % SAMPLES), at(y, s / SAMPLES)))
                    .sum();
                sum / (SAMPLES * SAMPLES) as f32
            };
            pixels.push((average(&background) * 255.0) as u8);
            let white = average(&symbol);
            pixels.extend(ORANGE.map(|c| c + (white * f32::from(255 - c)) as u8));
        }
    }
    (size, size, pixels)
}

type Properties = HashMap<String, OwnedValue>;
/// Id, properties, children.
type Layout = (i32, Properties, Vec<OwnedValue>);

const ROOT: i32 = 0;
const TITLE: i32 = 1;
const SEPARATOR: i32 = 2;
const STOP: i32 = 3;

struct Menu {
    title: String,
    stop: fn(),
}

impl Menu {
    fn properties(&self, id: i32) -> Option<Properties> {
        let text = |s: &str| OwnedValue::from(Str::from(s.to_owned()));
        let list = match id {
            ROOT => vec![("children-display", text("submenu"))],
            // "_" marks a shortcut key, "__" is an underscore
            TITLE => vec![
                ("label", text(&self.title.replace('_', "__"))),
                ("enabled", false.into()),
            ],
            SEPARATOR => vec![("type", text("separator"))],
            STOP => vec![("label", text("Stop streaming"))],
            _ => return None,
        };
        Some(list.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }

    fn layout(&self, id: i32) -> Option<Layout> {
        let children = if id == ROOT {
            [TITLE, SEPARATOR, STOP]
                .into_iter()
                .filter_map(|id| {
                    let item = (id, self.properties(id)?, Vec::<OwnedValue>::new());
                    Value::from(Structure::from(item)).try_into().ok()
                })
                .collect()
        } else {
            Vec::new()
        };
        Some((id, self.properties(id)?, children))
    }

    fn handle(&self, id: i32, event: &str) {
        if id == STOP && event == "clicked" {
            (self.stop)();
        }
    }
}

/// The menu never changes, so there are no signals, and hosts get all
/// properties even if they ask for some.
#[interface(name = "com.canonical.dbusmenu")]
impl Menu {
    #[zbus(out_args("revision", "layout"))]
    fn get_layout(
        &self,
        parent_id: i32,
        _recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> zbus::fdo::Result<(u32, Layout)> {
        let layout = self.layout(parent_id);
        Ok((1, layout.ok_or(InvalidArgs("no such item".into()))?))
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        _property_names: Vec<String>,
    ) -> Vec<(i32, Properties)> {
        let ids = if ids.is_empty() {
            vec![ROOT, TITLE, SEPARATOR, STOP]
        } else {
            ids
        };
        ids.into_iter()
            .filter_map(|id| Some((id, self.properties(id)?)))
            .collect()
    }

    fn get_property(&self, id: i32, name: &str) -> zbus::fdo::Result<OwnedValue> {
        self.properties(id)
            .and_then(|mut p| p.remove(name))
            .ok_or(InvalidArgs("no such property".into()))
    }

    fn event(&self, id: i32, event_id: &str, _data: Value<'_>, _timestamp: u32) {
        self.handle(id, event_id);
    }

    /// Returns the ids not found.
    fn event_group(&self, events: Vec<(i32, String, OwnedValue, u32)>) -> Vec<i32> {
        for (id, event, ..) in &events {
            self.handle(*id, event);
        }
        let ids = events.iter().map(|e| e.0);
        ids.filter(|id| !(ROOT..=STOP).contains(id)).collect()
    }

    /// Returns whether the menu has changed.
    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    #[zbus(out_args("updates_needed", "id_errors"))]
    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use zbus::zvariant::Type;

    use super::*;

    #[test]
    fn own_icon_only_where_the_desktop_shows_none() {
        assert!(has_own_icon(true, "ubuntu:GNOME"));
        assert!(has_own_icon(true, "KDE"));
        assert!(!has_own_icon(true, "sway"));
        assert!(!has_own_icon(false, "GNOME"));
        assert!(!has_own_icon(false, "X-Cinnamon"));
        assert!(!has_own_icon(false, ""));
    }

    #[test]
    fn menu_layout() {
        let menu = Menu {
            title: "to my_tv".into(),
            stop: || (),
        };
        assert_eq!(<(u32, Layout)>::SIGNATURE.to_string(), "(u(ia{sv}av))");
        let (id, _, children) = menu.layout(ROOT).unwrap();
        assert_eq!((id, children.len()), (ROOT, 3));
        for child in &children {
            assert_eq!(child.value_signature().to_string(), "(ia{sv}av)");
        }
        let label = menu.get_property(TITLE, "label").unwrap();
        assert_eq!(label, OwnedValue::from(Str::from("to my__tv")));
        assert!(menu.layout(4).is_none());
    }

    #[test]
    fn only_a_click_on_stop_stops() {
        static STOPS: AtomicU32 = AtomicU32::new(0);
        let menu = Menu {
            title: String::new(),
            stop: || {
                STOPS.fetch_add(1, Ordering::Relaxed);
            },
        };
        menu.handle(STOP, "hovered");
        menu.handle(ROOT, "opened");
        menu.handle(TITLE, "clicked");
        assert_eq!(STOPS.load(Ordering::Relaxed), 0);
        let click = |id| (id, "clicked".to_owned(), 0.into(), 0);
        assert_eq!(menu.event_group(vec![click(STOP), click(9)]), [9]);
        assert_eq!(STOPS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn icon_is_white_on_orange() {
        let (w, h, pixels) = icon(24);
        assert_eq!(pixels.len() as i32, w * h * 4);
        let at = |x: usize, y: usize| &pixels[(y * 24 + x) * 4..][..4];
        assert_eq!(at(0, 0)[0], 0);
        assert_eq!(at(1, 12), [255, 0xff, 0x78, 0]);
        assert_eq!(at(12, 5), [255; 4]);
    }
}
