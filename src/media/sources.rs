//! What can be captured apart from the whole screen: a monitor or a window.

use anyhow::{Result, bail};
use serde::{Serialize, Serializer};

/// Name that leaves the choice to the desktop.
const ASK: &str = "ask";

/// The part of the screen to capture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Part {
    #[default]
    All,
    Monitor(Choice),
    Window(Choice),
}

/// A monitor or window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// The desktop asks the user (Wayland).
    Ask,
    Named(String),
}

impl From<&str> for Choice {
    fn from(name: &str) -> Self {
        if name == ASK {
            Self::Ask
        } else {
            Self::Named(name.into())
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Monitor {
    pub name: String,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub primary: bool,
}

#[derive(Debug, Serialize)]
pub struct Window {
    /// Shown as `0x…`.
    #[serde(serialize_with = "as_hex")]
    pub id: u64,
    pub title: String,
    pub program: String,
}

fn as_hex<S: Serializer>(id: &u64, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(&format_args!("{id:#x}"))
}

/// The monitor called `name`.
pub fn monitor<'a>(all: &'a [Monitor], name: &str) -> Result<&'a Monitor> {
    if let Some(found) = all.iter().find(|m| m.name.eq_ignore_ascii_case(name)) {
        return Ok(found);
    }
    let names: Vec<_> = all.iter().map(|m| m.name.as_str()).collect();
    bail!("no monitor {name:?}, only: {}", names.join(", "))
}

/// The window with this id or title; part of the title will do if only one
/// window has it.
pub fn window<'a>(all: &'a [Window], wanted: &str) -> Result<&'a Window> {
    let id = wanted.strip_prefix("0x");
    let id = id.and_then(|digits| u64::from_str_radix(digits, 16).ok());
    if let Some(found) = all.iter().find(|w| Some(w.id) == id) {
        return Ok(found);
    }
    let lower = wanted.to_lowercase();
    let with = |fits: &dyn Fn(&str) -> bool| -> Vec<&'a Window> {
        let fits = |w: &&Window| fits(&w.title.to_lowercase());
        all.iter().filter(fits).collect()
    };
    let mut found = with(&|title| title == lower);
    if found.is_empty() {
        found = with(&|title| title.contains(&lower));
    }
    match found[..] {
        [one] => Ok(one),
        [] => bail!("no window {wanted:?}; `uxcast sources` lists them"),
        _ => {
            let list = found
                .iter()
                .map(|w| format!("\n  {:#x}  {}", w.id, w.title));
            bail!(
                "several windows fit {wanted:?}, use the id:{}",
                list.collect::<String>()
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows(titles: &[&str]) -> Vec<Window> {
        let window = |(id, title): (u64, &&str)| Window {
            id,
            title: (*title).into(),
            program: String::new(),
        };
        (1..).zip(titles).map(window).collect()
    }

    #[test]
    fn window_by_id_title_or_part_of_it() {
        let all = windows(&["Film", "Film - Player", "Über uns"]);
        let id = |wanted| window(&all, wanted).map(|w| w.id);
        assert_eq!(id("0x2").unwrap(), 2);
        assert_eq!(id("film").unwrap(), 1, "the whole title first");
        assert_eq!(id("player").unwrap(), 2);
        assert_eq!(id("über").unwrap(), 3);
        assert!(id("music").is_err());
        let several = id("l").unwrap_err().to_string();
        assert!(
            several.contains("0x1") && several.contains("0x2"),
            "{several}"
        );
    }

    #[test]
    fn window_as_json() {
        let mut window = windows(&["Film"]).remove(0);
        window.id = 0x1a0_0003;
        assert_eq!(
            serde_json::to_string(&window).unwrap(),
            r#"{"id":"0x1a00003","title":"Film","program":""}"#
        );
    }

    #[test]
    fn monitor_by_name() {
        let all = ["DP-1", "HDMI-1"].map(|name| Monitor {
            name: name.into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: false,
        });
        assert_eq!(monitor(&all, "hdmi-1").unwrap().name, "HDMI-1");
        let error = monitor(&all, "VGA").unwrap_err().to_string();
        assert!(error.contains("DP-1, HDMI-1"), "{error}");
    }
}
