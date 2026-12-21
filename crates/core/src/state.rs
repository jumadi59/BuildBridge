//! The build job state machine (spec §5).
//!
//! This module is pure: it only answers "is this transition legal". Applying
//! transitions atomically (together with event writes) is the database layer's job.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobState {
    Created,
    Receiving,
    Queued,
    Preflight,
    Preparing,
    Building,
    Packaging,
    ArtifactsReady,
    Uploading,
    UploadUncertain,
    AppleProcessing,
    NeedsAction,
    Distributing,
    TestflightReady,
    Completed,
    Failed,
    Cancelled,
    /// A local stage was cut short by an agent restart; explicit retry required.
    Interrupted,
}

use JobState::*;

impl JobState {
    pub const ALL: [JobState; 18] = [
        Created,
        Receiving,
        Queued,
        Preflight,
        Preparing,
        Building,
        Packaging,
        ArtifactsReady,
        Uploading,
        UploadUncertain,
        AppleProcessing,
        NeedsAction,
        Distributing,
        TestflightReady,
        Completed,
        Failed,
        Cancelled,
        Interrupted,
    ];

    /// States that occupy the single compile slot (fixed concurrency of 1).
    pub const COMPILE_SLOT: [JobState; 5] = [Preflight, Preparing, Building, Packaging, ArtifactsReady];

    pub fn as_str(self) -> &'static str {
        match self {
            Created => "CREATED",
            Receiving => "RECEIVING",
            Queued => "QUEUED",
            Preflight => "PREFLIGHT",
            Preparing => "PREPARING",
            Building => "BUILDING",
            Packaging => "PACKAGING",
            ArtifactsReady => "ARTIFACTS_READY",
            Uploading => "UPLOADING",
            UploadUncertain => "UPLOAD_UNCERTAIN",
            AppleProcessing => "APPLE_PROCESSING",
            NeedsAction => "NEEDS_ACTION",
            Distributing => "DISTRIBUTING",
            TestflightReady => "TESTFLIGHT_READY",
            Completed => "COMPLETED",
            Failed => "FAILED",
            Cancelled => "CANCELLED",
            Interrupted => "INTERRUPTED",
        }
    }

    /// Final states: no further transition is possible.
    pub fn is_terminal(self) -> bool {
        matches!(self, Completed | TestflightReady | Failed | Cancelled)
    }

    /// States of the Apple-side phase. When no deployment task is running, a job
    /// in one of them is waiting for an operator (or a resume), so watchers can stop.
    pub fn is_deployment_phase(self) -> bool {
        matches!(
            self,
            Uploading | UploadUncertain | AppleProcessing | NeedsAction | Distributing
        )
    }

    /// Whether this state holds the compile slot.
    pub fn holds_compile_slot(self) -> bool {
        Self::COMPILE_SLOT.contains(&self)
    }

    /// States reached while the worker is actively executing local stages.
    pub fn is_active_local(self) -> bool {
        self.holds_compile_slot()
    }

    /// States the agent can move to `Cancelled` immediately, without a running
    /// task having to stop first.
    pub fn is_idle_cancellable(self) -> bool {
        matches!(self, Created | Receiving | Queued | Interrupted | NeedsAction)
    }

    /// The legal successors of this state.
    pub fn allowed_next(self) -> &'static [JobState] {
        match self {
            Created => &[Receiving, Failed, Cancelled],
            Receiving => &[Queued, Failed, Cancelled],
            Queued => &[Preflight, Failed, Cancelled],
            Preflight => &[Preparing, Failed, Cancelled, Interrupted],
            Preparing => &[Building, Failed, Cancelled, Interrupted],
            Building => &[Packaging, Failed, Cancelled, Interrupted],
            Packaging => &[ArtifactsReady, Failed, Cancelled, Interrupted],
            ArtifactsReady => &[Completed, Uploading, Failed, Cancelled, Interrupted],
            Uploading => &[AppleProcessing, UploadUncertain, Failed, Cancelled],
            UploadUncertain => &[AppleProcessing, Uploading, NeedsAction, Failed],
            AppleProcessing => &[Distributing, NeedsAction, Completed, Failed],
            NeedsAction => &[AppleProcessing, Distributing, Failed, Cancelled],
            Distributing => &[TestflightReady, NeedsAction, Failed],
            Interrupted => &[Queued, Failed, Cancelled],
            TestflightReady | Completed | Failed | Cancelled => &[],
        }
    }

    pub fn can_transition_to(self, next: JobState) -> bool {
        self.allowed_next().contains(&next)
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JobState {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|st| st.as_str() == s)
            .ok_or_else(|| format!("unknown job state `{s}`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn happy_path_build_only() {
        let path = [
            Created,
            Receiving,
            Queued,
            Preflight,
            Preparing,
            Building,
            Packaging,
            ArtifactsReady,
            Completed,
        ];
        for w in path.windows(2) {
            assert!(w[0].can_transition_to(w[1]), "{} -> {}", w[0], w[1]);
        }
    }

    #[test]
    fn happy_path_testflight() {
        let path = [
            ArtifactsReady,
            Uploading,
            AppleProcessing,
            Distributing,
            TestflightReady,
        ];
        for w in path.windows(2) {
            assert!(w[0].can_transition_to(w[1]), "{} -> {}", w[0], w[1]);
        }
        assert!(Uploading.can_transition_to(UploadUncertain));
        assert!(UploadUncertain.can_transition_to(AppleProcessing));
        assert!(UploadUncertain.can_transition_to(NeedsAction));
        assert!(AppleProcessing.can_transition_to(NeedsAction));
        assert!(NeedsAction.can_transition_to(AppleProcessing));
        assert!(UploadUncertain.can_transition_to(Uploading), "explicit re-upload");
        assert!(!Uploading.can_transition_to(NeedsAction));
        assert!(AppleProcessing.is_deployment_phase() && !Queued.is_deployment_phase());
        assert!(AppleProcessing.can_transition_to(Completed));
    }

    #[test]
    fn terminal_states_have_no_successors() {
        for s in JobState::ALL {
            if s.is_terminal() {
                assert!(s.allowed_next().is_empty(), "{s}");
            } else {
                assert!(!s.allowed_next().is_empty(), "{s}");
            }
        }
    }

    #[test]
    fn nonterminal_states_can_fail() {
        for s in JobState::ALL {
            if !s.is_terminal() {
                assert!(s.can_transition_to(Failed), "{s} must be able to fail");
            }
        }
    }

    #[test]
    fn no_self_or_backward_skips() {
        for s in JobState::ALL {
            assert!(!s.can_transition_to(s), "{s} self transition");
        }
        assert!(!Queued.can_transition_to(Building));
        assert!(!Created.can_transition_to(Queued));
        assert!(!Building.can_transition_to(Queued));
        assert!(!Completed.can_transition_to(Failed));
        assert!(!Cancelled.can_transition_to(Queued));
    }

    #[test]
    fn local_stages_may_be_interrupted_but_uploads_are_uncertain_instead() {
        for s in JobState::COMPILE_SLOT {
            assert!(s.can_transition_to(Interrupted), "{s}");
        }
        assert!(!Uploading.can_transition_to(Interrupted));
        assert!(Interrupted.can_transition_to(Queued));
    }

    #[test]
    fn apple_accepted_uploads_cannot_be_cancelled() {
        assert!(!AppleProcessing.can_transition_to(Cancelled));
        assert!(!Distributing.can_transition_to(Cancelled));
        assert!(Uploading.can_transition_to(Cancelled));
    }

    #[test]
    fn string_roundtrip() {
        for s in JobState::ALL {
            assert_eq!(s.as_str().parse::<JobState>().unwrap(), s);
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!("\"{}\"", s.as_str()));
        }
    }

    #[test]
    fn compile_slot_states() {
        assert!(Building.holds_compile_slot());
        assert!(!Queued.holds_compile_slot());
        assert!(!Uploading.holds_compile_slot());
        assert!(!AppleProcessing.holds_compile_slot());
    }
}
