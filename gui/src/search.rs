//! The search for receivers, whatever the GUI is made with.

use std::cell::Cell;
use std::time::Duration;

use futures_channel::oneshot;

use crate::i18n::tr;

/// Pause between two searches.
pub const PAUSE: Duration = Duration::from_secs(2);
/// A receiver goes from the list if this many searches in a row miss it.
const MISSES: u32 = 2;

/// The receivers in the list, by name.
#[derive(Default)]
pub struct Found {
    /// With the number of searches that missed them.
    all: Vec<(String, u32)>,
}

/// What a search has changed.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    pub gone: Vec<String>,
    /// They follow the others.
    pub new: Vec<String>,
}

impl Changes {
    pub fn none(&self) -> bool {
        self.gone.is_empty() && self.new.is_empty()
    }
}

impl Found {
    /// Take over what a search has found.
    pub fn update(&mut self, now: Vec<String>) -> Changes {
        let mut changes = Changes::default();
        self.all.retain_mut(|(name, missed)| {
            *missed = if now.contains(name) { 0 } else { *missed + 1 };
            let stays = *missed < MISSES;
            if !stays {
                changes.gone.push(name.clone());
            }
            stays
        });
        for name in now {
            if !self.all.iter().any(|(n, _)| *n == name) {
                self.all.push((name.clone(), 0));
                changes.new.push(name);
            }
        }
        changes
    }

    // Slint does not need them all
    #[cfg_attr(slint_gui, allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.all.iter().map(|(name, _)| name.as_str())
    }

    /// Which one to choose after a change, if `chosen` was before: the only one
    /// if none was. Never another one instead of one that is gone: the user may
    /// be about to share.
    pub fn choose(&self, chosen: Option<&str>) -> Option<&str> {
        match (chosen, &self.all[..]) {
            (Some(chosen), _) => self.names().find(|n| *n == chosen),
            (None, [(only, _)]) => Some(only),
            _ => None,
        }
    }
}

/// The names a search has found, and what to show if there are none.
pub fn explain(result: Result<Vec<String>, String>) -> (Vec<String>, &'static str, String) {
    match result {
        Ok(names) => (
            names,
            tr("No receivers found"),
            tr("Is UxPlay running, with -open?").into(),
        ),
        Err(e) => (Vec::new(), tr("Cannot search for receivers"), e),
    }
}

/// Whether the user is at the window; without them there is no need to search.
#[derive(Default)]
pub struct Presence {
    away: Cell<bool>,
    back: Cell<Option<oneshot::Sender<()>>>,
}

impl Presence {
    pub fn set(&self, here: bool) {
        self.away.set(!here);
        if let Some(back) = self.back.take().filter(|_| here) {
            let _ = back.send(());
        }
    }

    #[cfg_attr(slint_gui, allow(dead_code))]
    pub fn is_here(&self) -> bool {
        !self.away.get()
    }

    /// Wait until the user is back. For one task only.
    pub async fn wait(&self) {
        while self.away.get() {
            let (back, waiting) = oneshot::channel();
            self.back.set(Some(back));
            let _ = waiting.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|&n| n.into()).collect()
    }

    #[test]
    fn a_receiver_goes_after_two_misses() {
        let mut found = Found::default();
        let changes = found.update(names(&["A", "B", "A"]));
        assert_eq!(changes.new, ["A", "B"]);
        assert!(found.update(names(&["B"])).none(), "missed once");
        assert!(found.update(names(&["A", "B"])).none());
        assert!(found.update(names(&["B"])).none(), "counted anew");
        let changes = found.update(names(&["B", "C"]));
        assert_eq!((changes.gone, changes.new), (names(&["A"]), names(&["C"])));
        assert!(found.names().eq(["B", "C"]));
    }

    #[test]
    fn only_a_single_receiver_is_chosen_by_itself() {
        let mut found = Found::default();
        assert_eq!(found.choose(None), None);
        found.update(names(&["A"]));
        assert_eq!(found.choose(None), Some("A"));
        assert_eq!(found.choose(Some("B")), None, "not instead of another");
        found.update(names(&["A", "B"]));
        assert_eq!(found.choose(None), None);
        assert_eq!(found.choose(Some("B")), Some("B"));
    }

    #[test]
    fn waits_only_while_the_user_is_away() {
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        let mut context = Context::from_waker(Waker::noop());
        let presence = Presence::default();
        assert!(pin!(presence.wait()).poll(&mut context).is_ready());
        presence.set(false);
        let mut wait = pin!(presence.wait());
        assert_eq!(wait.as_mut().poll(&mut context), Poll::Pending);
        presence.set(false);
        assert_eq!(wait.as_mut().poll(&mut context), Poll::Pending);
        presence.set(true);
        assert!(wait.as_mut().poll(&mut context).is_ready());
    }
}
