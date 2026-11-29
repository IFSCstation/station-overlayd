//! Generic notification model and queue (docs/notifications.md §3).
//!
//! Pure Rust: no Wayland, evdev or Slint dependencies, so the queue and the
//! duration rules are covered by display-free unit tests.

use std::collections::VecDeque;
use std::time::Duration;

/// Default display time for a generic notification.
pub const GENERIC_DURATION: Duration = Duration::from_secs(4);
/// Default display time for a trophy unlock.
pub const TROPHY_DURATION: Duration = Duration::from_secs(7);
/// Upper bound for any client-supplied duration.
pub const MAX_DURATION: Duration = Duration::from_secs(30);
/// Maximum number of notifications waiting behind the visible one.
pub const MAX_PENDING: usize = 8;

/// Trophy tiers rendered with their own accent colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrophyLevel {
    Bronze,
    Silver,
    Gold,
    Platinum,
}

impl TrophyLevel {
    /// Parse the wire spelling (`bronze`, `silver`, `gold`, `platinum`).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "bronze" => Some(Self::Bronze),
            "silver" => Some(Self::Silver),
            "gold" => Some(Self::Gold),
            "platinum" => Some(Self::Platinum),
            _ => None,
        }
    }

    /// Stable index used by the Slint card (0 = bronze .. 3 = platinum).
    pub const fn index(self) -> i32 {
        match self {
            Self::Bronze => 0,
            Self::Silver => 1,
            Self::Gold => 2,
            Self::Platinum => 3,
        }
    }
}

/// What a notification represents. Adding a kind means one variant and one
/// UI branch; the IPC payload does not change shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Generic,
    Trophy { level: TrophyLevel },
}

/// A validated notification ready for the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// Trimmed dedupe key; `None` means "never deduplicate".
    pub id: Option<String>,
    pub kind: Kind,
    pub title: String,
    pub description: String,
    /// Notification-specific artwork path. Validated, never opened by the
    /// POC (IPC must not become an arbitrary-file-read primitive).
    pub icon: Option<String>,
    /// Always finite and positive.
    pub duration: Duration,
}

impl Notification {
    /// Index used by the Slint card: 0 = generic, 1 = trophy.
    pub const fn kind_index(&self) -> i32 {
        match self.kind {
            Kind::Generic => 0,
            Kind::Trophy { .. } => 1,
        }
    }

    /// Trophy level index, or 0 for a generic notification.
    pub const fn level_index(&self) -> i32 {
        match self.kind {
            Kind::Generic => 0,
            Kind::Trophy { level } => level.index(),
        }
    }
}

/// Outcome of a `Center::push`, which tells the platform what to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The queue was empty; this item is now current.
    Activated,
    /// The currently visible item was replaced; restart its timer.
    ReplacedCurrent,
    /// A pending item was replaced in place; its queue position is unchanged.
    ReplacedPending,
    /// Appended behind the visible item.
    Queued,
    /// Appended after dropping the oldest pending item.
    QueuedDroppedOldest,
}

/// One visible notification plus a bounded FIFO of pending ones.
#[derive(Debug, Default)]
pub struct Center {
    current: Option<Notification>,
    pending: VecDeque<Notification>,
}

impl Center {
    pub fn new() -> Self {
        Self::default()
    }

    /// Accept a validated notification according to docs/notifications.md §3:
    /// current ID replaces in place (timer reset by the caller), pending ID
    /// replaces in place (position preserved), otherwise append; the oldest
    /// pending item is dropped when the queue is full. The current item is
    /// never dropped for capacity.
    pub fn push(&mut self, notification: Notification) -> Change {
        if let Some(id) = notification.id.as_deref() {
            if self
                .current
                .as_ref()
                .and_then(|current| current.id.as_deref())
                == Some(id)
            {
                self.current = Some(notification);
                return Change::ReplacedCurrent;
            }
            if let Some(pending) = self
                .pending
                .iter_mut()
                .find(|item| item.id.as_deref() == Some(id))
            {
                *pending = notification;
                return Change::ReplacedPending;
            }
        }

        if self.current.is_none() {
            self.current = Some(notification);
            return Change::Activated;
        }

        let dropped = if self.pending.len() >= MAX_PENDING {
            self.pending.pop_front();
            true
        } else {
            false
        };
        self.pending.push_back(notification);
        if dropped {
            Change::QueuedDroppedOldest
        } else {
            Change::Queued
        }
    }

    /// Drop the current item and promote the next pending one, if any.
    ///
    /// Returns the new current item (a clone for presentation) or `None` when
    /// the queue is now empty.
    pub fn advance(&mut self) -> Option<Notification> {
        self.current = self.pending.pop_front();
        self.current.clone()
    }

    /// Discard current and pending items. Returns whether a current existed.
    pub fn clear(&mut self) -> bool {
        let had_current = self.current.is_some();
        self.current = None;
        self.pending.clear();
        had_current
    }

    pub fn current(&self) -> Option<&Notification> {
        self.current.as_ref()
    }

    /// Number of queued items (used by introspection/tests).
    #[allow(dead_code)]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Whether both the visible slot and the queue are empty.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.current.is_none() && self.pending.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(id: Option<&str>, title: &str) -> Notification {
        Notification {
            id: id.map(str::to_string),
            kind: Kind::Generic,
            title: title.to_string(),
            description: String::new(),
            icon: None,
            duration: GENERIC_DURATION,
        }
    }

    #[test]
    fn empty_center_activates_first_item() {
        let mut center = Center::new();
        assert_eq!(center.push(notification(None, "one")), Change::Activated);
        assert_eq!(center.current().unwrap().title, "one");
        assert_eq!(center.pending_len(), 0);
    }

    #[test]
    fn fifo_order_and_one_visible() {
        let mut center = Center::new();
        center.push(notification(None, "one"));
        assert_eq!(center.push(notification(None, "two")), Change::Queued);
        assert_eq!(center.push(notification(None, "three")), Change::Queued);
        assert_eq!(center.current().unwrap().title, "one");
        assert_eq!(center.advance().unwrap().title, "two");
        assert_eq!(center.current().unwrap().title, "two");
        assert_eq!(center.advance().unwrap().title, "three");
        assert_eq!(center.advance(), None);
        assert!(center.is_empty());
    }

    #[test]
    fn duplicate_current_replaces_in_place() {
        let mut center = Center::new();
        center.push(notification(Some("a"), "one"));
        center.push(notification(None, "other"));
        let mut replacement = notification(Some("a"), "updated");
        replacement.duration = TROPHY_DURATION;
        assert_eq!(center.push(replacement), Change::ReplacedCurrent);
        assert_eq!(center.current().unwrap().title, "updated");
        assert_eq!(center.pending_len(), 1);
    }

    #[test]
    fn duplicate_pending_preserves_position_and_does_not_drop() {
        let mut center = Center::new();
        center.push(notification(None, "current"));
        for i in 0..MAX_PENDING {
            center.push(notification(Some(&format!("p{i}")), &format!("p{i}")));
        }
        assert_eq!(center.pending_len(), MAX_PENDING);
        let mut replacement = notification(Some("p3"), "updated");
        replacement.duration = TROPHY_DURATION;
        assert_eq!(center.push(replacement), Change::ReplacedPending);
        assert_eq!(center.pending_len(), MAX_PENDING);
        // Replacements keep the original position: p0..p3(updated)..p7.
        assert_eq!(center.advance().unwrap().title, "p0");
        assert_eq!(center.advance().unwrap().title, "p1");
        assert_eq!(center.advance().unwrap().title, "p2");
        assert_eq!(center.advance().unwrap().title, "updated");
    }

    #[test]
    fn overflow_drops_oldest_pending_and_keeps_current() {
        let mut center = Center::new();
        center.push(notification(None, "current"));
        for i in 0..MAX_PENDING {
            center.push(notification(None, &format!("p{i}")));
        }
        assert_eq!(
            center.push(notification(None, "overflow")),
            Change::QueuedDroppedOldest
        );
        assert_eq!(center.current().unwrap().title, "current");
        assert_eq!(center.pending_len(), MAX_PENDING);
        assert_eq!(center.advance().unwrap().title, "p1");
    }

    #[test]
    fn no_id_never_deduplicates() {
        let mut center = Center::new();
        center.push(notification(None, "same"));
        assert_eq!(center.push(notification(None, "same")), Change::Queued);
        assert_eq!(center.pending_len(), 1);
    }

    #[test]
    fn ids_are_case_sensitive_and_only_match_same_slot() {
        let mut center = Center::new();
        center.push(notification(Some("ID"), "current"));
        center.push(notification(Some("id"), "pending"));
        assert_eq!(
            center.push(notification(Some("ID"), "current updated")),
            Change::ReplacedCurrent
        );
        assert_eq!(center.pending_len(), 1);
        assert_eq!(center.current().unwrap().title, "current updated");
    }

    #[test]
    fn clear_removes_everything() {
        let mut center = Center::new();
        center.push(notification(None, "one"));
        center.push(notification(None, "two"));
        assert!(center.clear());
        assert!(center.is_empty());
        assert!(!center.clear());
    }
}
