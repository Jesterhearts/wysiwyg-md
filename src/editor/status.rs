use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

/// Medium timeout after which transient status-bar notifications (such as
/// "Saved <path>" or "Copied") revert to the default ribbon.
pub const STATUS_MESSAGE_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfirmAction {
    CloseTab,
    ReloadTab,
    QuitAll,
}

impl ConfirmAction {
    pub(crate) fn prompt(self) -> &'static str {
        match self {
            Self::CloseTab => {
                " Unsaved edits. Press Ctrl-W again to discard this tab or Ctrl-S to save."
            }
            Self::ReloadTab => {
                " Unsaved edits. Press Ctrl-R again to reload from disk and discard edits."
            }
            Self::QuitAll => " Unsaved edits. Press Ctrl-Q again to discard edits in ALL tabs.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConflictKind {
    ChangedAgain,
    AlreadyExists,
    ChangedOnDisk,
    LineEndingsOnly { can_reload: bool },
    FormatOnSaveOnly,
}

impl ConflictKind {
    pub(crate) fn prompt(self) -> &'static str {
        match self {
            Self::ChangedAgain => {
                " File changed again on disk. Ctrl-D to merge, Ctrl-O to overwrite, Esc to cancel."
            }
            Self::AlreadyExists => {
                " File already exists on disk. Ctrl-D to merge, Ctrl-O to overwrite, Esc to cancel."
            }
            Self::ChangedOnDisk => {
                " File changed on disk. Ctrl-D to merge, Ctrl-O to overwrite, Esc to cancel."
            }
            Self::LineEndingsOnly { can_reload: true } => {
                " Only line endings differ on disk. Ctrl-O to overwrite, Ctrl-R to reload, Esc to \
                 cancel."
            }
            Self::LineEndingsOnly { can_reload: false } => {
                " Only line endings differ on disk. Ctrl-O to overwrite, Esc to cancel."
            }
            Self::FormatOnSaveOnly => {
                " Buffer matches disk; format-on-save would reformat it. Ctrl-O to format and \
                 overwrite, Esc to cancel."
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Conflict {
    pub(crate) path: PathBuf,
    pub(crate) disk: String,
    pub(crate) kind: ConflictKind,
}

/// Mutually exclusive status-bar override state.
///
/// Interactive confirmations (`Confirm`) and save conflicts (`Conflict`) stay
/// visible until the user responds so armed keys such as Ctrl-O or a second
/// Ctrl-Q never act without their prompt on screen. Transient messages start as
/// `PendingMessage` during command execution and transition to `TimedMessage`
/// when first displayed, so slow commands (such as saving, reloading, or
/// formatting) never eat into `STATUS_MESSAGE_TIMEOUT`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum StatusOverride {
    #[default]
    Default,
    Confirm(ConfirmAction),
    Conflict(Conflict),
    PendingMessage(String),
    TimedMessage {
        text: String,
        expires_at: Instant,
    },
}

impl StatusOverride {
    pub(crate) fn set_confirm(
        &mut self,
        action: ConfirmAction,
    ) {
        *self = Self::Confirm(action);
    }

    pub(crate) fn set_conflict(
        &mut self,
        conflict: Conflict,
    ) {
        *self = Self::Conflict(conflict);
    }

    pub(crate) fn set_message(
        &mut self,
        text: impl Into<String>,
    ) {
        let text = text.into();
        if text.is_empty() {
            *self = Self::Default;
        } else {
            *self = Self::PendingMessage(text);
        }
    }

    pub(crate) fn arm_deadline(
        &mut self,
        now: Instant,
    ) {
        if matches!(self, Self::PendingMessage(_)) {
            let Self::PendingMessage(text) = std::mem::take(self) else {
                unreachable!();
            };
            *self = Self::TimedMessage {
                text,
                expires_at: now + STATUS_MESSAGE_TIMEOUT,
            };
        }
    }

    pub(crate) fn expire(
        &mut self,
        now: Instant,
    ) -> bool {
        if matches!(self, Self::TimedMessage { expires_at, .. } if now >= *expires_at) {
            *self = Self::Default;
            true
        } else {
            false
        }
    }

    /// Consumes any armed confirmation or conflict prompt at the start of an
    /// input turn and resets the status bar to `Default`.
    pub(crate) fn take_for_input(&mut self) -> (Option<ConfirmAction>, Option<Conflict>) {
        match std::mem::take(self) {
            Self::Confirm(action) => (Some(action), None),
            Self::Conflict(conflict) => (None, Some(conflict)),
            Self::Default | Self::PendingMessage(_) | Self::TimedMessage { .. } => (None, None),
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        match self {
            Self::TimedMessage { expires_at, .. } => Some(*expires_at),
            Self::Default | Self::Confirm(_) | Self::Conflict(_) | Self::PendingMessage(_) => None,
        }
    }

    pub(crate) fn is_pending_message(&self) -> bool {
        matches!(self, Self::PendingMessage(_))
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::PendingMessage(text) | Self::TimedMessage { text, .. } => text,
            Self::Default | Self::Confirm(_) | Self::Conflict(_) => "",
        }
    }

    pub(crate) fn confirm(&self) -> Option<ConfirmAction> {
        match self {
            Self::Confirm(action) => Some(*action),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn has_conflict(&self) -> bool {
        matches!(self, Self::Conflict(_))
    }

    pub(crate) fn override_text(&self) -> Option<&str> {
        match self {
            Self::Default => None,
            Self::Confirm(action) => Some(action.prompt()),
            Self::Conflict(conflict) => Some(conflict.kind.prompt()),
            Self::PendingMessage(text) | Self::TimedMessage { text, .. } => Some(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;
    use std::time::Instant;

    use super::ConfirmAction;
    use super::Conflict;
    use super::ConflictKind;
    use super::STATUS_MESSAGE_TIMEOUT;
    use super::StatusOverride;

    #[test]
    fn transient_message_arms_keeps_original_deadline_and_expires() {
        let t0 = Instant::now();
        let mut status = StatusOverride::default();
        assert_eq!(status.override_text(), None);
        assert_eq!(status.deadline(), None);
        assert!(!status.expire(t0));

        status.set_message(" Copied");
        assert_eq!(status.message(), " Copied");
        assert_eq!(status.override_text(), Some(" Copied"));
        assert_eq!(status.deadline(), None);

        status.arm_deadline(t0);
        let expected_deadline = t0 + STATUS_MESSAGE_TIMEOUT;
        assert_eq!(status.deadline(), Some(expected_deadline));

        // Re-arming later does not extend an already armed message.
        status.arm_deadline(t0 + Duration::from_secs(2));
        assert_eq!(status.deadline(), Some(expected_deadline));

        // Before the deadline, expire leaves the message intact.
        assert!(!status.expire(expected_deadline - Duration::from_millis(1)));
        assert_eq!(status.message(), " Copied");

        // At the deadline, expire reverts to Default.
        assert!(status.expire(expected_deadline));
        assert_eq!(status, StatusOverride::Default);
        assert_eq!(status.override_text(), None);
        assert_eq!(status.deadline(), None);
    }

    #[test]
    fn setting_new_message_or_empty_resets_previous_state() {
        let t0 = Instant::now();
        let mut status = StatusOverride::default();

        status.set_message(" Copied");
        status.arm_deadline(t0);
        let t1 = t0 + Duration::from_secs(2);
        status.set_message(" Saved notes.md");
        status.arm_deadline(t1);
        assert_eq!(status.message(), " Saved notes.md");
        assert_eq!(status.deadline(), Some(t1 + STATUS_MESSAGE_TIMEOUT));

        status.set_message("");
        assert_eq!(status, StatusOverride::Default);
        assert_eq!(status.deadline(), None);
    }

    #[test]
    fn confirm_and_conflict_prompts_never_expire_and_consume_atomically() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(3600);
        let mut status = StatusOverride::default();

        status.set_confirm(ConfirmAction::QuitAll);
        status.arm_deadline(t0);
        assert_eq!(status.deadline(), None);
        assert!(!status.expire(later));
        assert_eq!(status.confirm(), Some(ConfirmAction::QuitAll));
        assert_eq!(
            status.override_text(),
            Some(ConfirmAction::QuitAll.prompt())
        );
        assert_eq!(
            status.take_for_input(),
            (Some(ConfirmAction::QuitAll), None)
        );
        assert_eq!(status, StatusOverride::Default);

        let conflict = Conflict {
            path: PathBuf::from("notes.md"),
            disk: "disk".into(),
            kind: ConflictKind::ChangedOnDisk,
        };
        status.set_conflict(conflict.clone());
        status.arm_deadline(t0);
        assert_eq!(status.deadline(), None);
        assert!(!status.expire(later));
        assert!(status.has_conflict());
        assert_eq!(
            status.override_text(),
            Some(ConflictKind::ChangedOnDisk.prompt())
        );
        assert_eq!(status.take_for_input(), (None, Some(conflict)));
        assert_eq!(status, StatusOverride::Default);
    }

    #[test]
    fn take_for_input_clears_timed_and_pending_messages() {
        let t0 = Instant::now();
        let mut status = StatusOverride::default();

        status.set_message(" Cut");
        assert_eq!(status.take_for_input(), (None, None));
        assert_eq!(status, StatusOverride::Default);

        status.set_message(" Saved notes.md");
        status.arm_deadline(t0);
        assert_eq!(status.take_for_input(), (None, None));
        assert_eq!(status, StatusOverride::Default);
        assert_eq!(status.deadline(), None);
    }
}
