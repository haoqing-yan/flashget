use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TaskStatus {
    Queued,
    Checking,
    Downloading,
    Paused,
    Completed,
    Failed,
}

impl TaskStatus {
    /// Whether the Task still needs work (used when restoring persisted tasks).
    pub(crate) fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Checking | Self::Downloading)
    }

    /// Whether no further work is expected (triggers persistence on completion).
    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::TaskStatus;

    #[test]
    fn serializes_to_camel_case_contract() {
        let cases = [
            (TaskStatus::Queued, "queued"),
            (TaskStatus::Checking, "checking"),
            (TaskStatus::Downloading, "downloading"),
            (TaskStatus::Paused, "paused"),
            (TaskStatus::Completed, "completed"),
            (TaskStatus::Failed, "failed"),
        ];
        for (status, expected) in cases {
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                format!("\"{expected}\"")
            );
        }
    }

    #[test]
    fn deserializes_from_front_end_strings() {
        assert_eq!(
            serde_json::from_str::<TaskStatus>("\"downloading\"").unwrap(),
            TaskStatus::Downloading
        );
    }

    #[test]
    fn classifies_active_and_terminal_states() {
        assert!(TaskStatus::Queued.is_active());
        assert!(TaskStatus::Checking.is_active());
        assert!(TaskStatus::Downloading.is_active());
        assert!(!TaskStatus::Paused.is_active());
        assert!(!TaskStatus::Completed.is_active());
        assert!(TaskStatus::Completed.is_terminal());
        assert!(TaskStatus::Failed.is_terminal());
        assert!(!TaskStatus::Paused.is_terminal());
    }
}
