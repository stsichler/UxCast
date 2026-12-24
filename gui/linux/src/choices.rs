//! What can be shared, as entries of the list.

use crate::cli::Sources;
use crate::i18n::{tr, tr_with};

/// Longest text of an entry, in characters.
const LONGEST: usize = 45;

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub label: String,
    /// Parameters of `uxcast cast` for it.
    pub args: Vec<String>,
}

impl Choice {
    fn new(label: impl Into<String>, args: &[&str]) -> Self {
        Self {
            label: label.into(),
            args: args.iter().map(|&a| a.into()).collect(),
        }
    }
}

pub fn choices(sources: &Sources) -> Vec<Choice> {
    if sources.ask {
        return vec![
            Choice::new(tr("Screen"), &[]),
            Choice::new(tr("Another screen…"), &["--monitor", "ask"]),
            Choice::new(tr("A window…"), &["--window", "ask"]),
        ];
    }
    let mut all = Vec::new();
    match sources.monitors.len() {
        0 | 1 => all.push(Choice::new(tr("Whole screen"), &[])),
        _ => all.push(Choice::new(tr("All monitors"), &[])),
    }
    if sources.monitors.len() > 1 {
        all.extend(sources.monitors.iter().map(|m| {
            let label = tr_with(
                "Monitor {name} ({width} × {height})",
                &[
                    ("name", &m.name),
                    ("width", &m.width.to_string()),
                    ("height", &m.height.to_string()),
                ],
            );
            Choice::new(label, &["--monitor", &m.name])
        }));
    }
    all.extend(sources.windows.iter().map(|w| {
        let title = if w.title.is_empty() {
            &w.program
        } else {
            &w.title
        };
        Choice::new(shorten(title), &["--window", &w.id])
    }));
    all
}

fn shorten(text: &str) -> String {
    if text.chars().count() <= LONGEST {
        return text.into();
    }
    let start: String = text.chars().take(LONGEST - 1).collect();
    format!("{}…", start.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Monitor, Window};

    fn labels(sources: &Sources) -> Vec<String> {
        choices(sources).into_iter().map(|c| c.label).collect()
    }

    #[test]
    fn single_monitors_only_if_there_are_several() {
        let monitor = |name: &str| Monitor {
            name: name.into(),
            width: 1920,
            height: 1080,
        };
        let mut s = Sources {
            monitors: vec![monitor("A")],
            ..Default::default()
        };
        assert_eq!(labels(&s), ["Whole screen"]);
        s.monitors.push(monitor("B"));
        assert_eq!(
            labels(&s),
            [
                "All monitors",
                "Monitor A (1920 × 1080)",
                "Monitor B (1920 × 1080)"
            ]
        );
        assert_eq!(choices(&s)[2].args, ["--monitor", "B"]);
    }

    #[test]
    fn long_titles_are_cut() {
        let title = "ä".repeat(100);
        let s = Sources {
            windows: vec![Window {
                id: "0x1".into(),
                title,
                program: String::new(),
            }],
            ..Default::default()
        };
        assert_eq!(labels(&s)[1].chars().count(), LONGEST);
        assert_eq!(choices(&s)[1].args, ["--window", "0x1"]);
    }

    #[test]
    fn the_desktop_asks_on_wayland() {
        let s = Sources {
            ask: true,
            ..Default::default()
        };
        assert_eq!(choices(&s).len(), 3);
    }
}
