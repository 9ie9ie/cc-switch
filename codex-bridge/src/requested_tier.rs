use serde::Serialize;
use serde_json::Value;

// This launcher is a separate binary. Never copy an arbitrary field into telemetry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RequestedTier {
    Fast,
    Default,
    Auto,
    Flex,
    Scale,
    Ultrafast,
}

// Absent means no change. Explicit null or an unrecognized value supersedes
// older evidence without asserting that the user selected a particular tier.
pub(crate) type TierChange = Option<Option<RequestedTier>>;

pub(crate) fn tier_field(field: Option<&Value>) -> TierChange {
    field.map(|v| match v.as_str().map(str::trim) {
        Some("priority" | "fast") => Some(RequestedTier::Fast),
        Some("default" | "standard") => Some(RequestedTier::Default),
        Some("auto") => Some(RequestedTier::Auto),
        Some("flex") => Some(RequestedTier::Flex),
        Some("scale") => Some(RequestedTier::Scale),
        Some("ultrafast") => Some(RequestedTier::Ultrafast),
        _ => None,
    })
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct StartTier {
    pub(crate) thread_change: TierChange,
    pub(crate) selected: Option<RequestedTier>,
    inherited: bool,
    first_conflict: Option<u64>,
}

impl StartTier {
    pub(crate) fn from_params(
        params: &Value,
        inherited: impl FnOnce() -> Option<RequestedTier>,
    ) -> Self {
        let thread_change = tier_field(params.get("serviceTier"));
        // Only serviceTierForTurn treats explicit null as inheritance.
        let explicit =
            tier_field(params.get("serviceTierForTurn").filter(|v| !v.is_null())).or(thread_change);
        Self {
            thread_change,
            selected: explicit.unwrap_or_else(inherited),
            inherited: explicit.is_none(),
            first_conflict: None,
        }
    }

    pub(crate) fn observe_thread_tier(&mut self, selected: Option<RequestedTier>, revision: u64) {
        if self.inherited && self.selected != selected {
            self.first_conflict.get_or_insert(revision);
        }
    }

    pub(crate) fn at_start(self, revision: u64) -> Option<RequestedTier> {
        // The thread changed while the RPC was pending. Only a turn already
        // observed starting before that change can use the original setting.
        self.selected
            .filter(|_| self.first_conflict.is_none_or(|at| revision < at))
    }
}

#[derive(Default, Debug)]
pub(crate) struct ThreadTier {
    pub(crate) selected: Option<RequestedTier>,
    revision: u64,
    last_notification: u64,
}

impl ThreadTier {
    pub(crate) fn apply(&mut self, change: TierChange, revision: u64) {
        if let Some(selected) = change {
            if revision >= self.revision {
                self.selected = selected;
                self.revision = revision;
            } else if revision > self.last_notification && self.selected != selected {
                // Conflicting writes acknowledged in reverse order do not establish
                // the final tier without a subsequent server settings snapshot.
                self.selected = None;
            }
        }
    }

    pub(crate) fn observe(&mut self, change: TierChange, revision: u64) {
        if change.is_some() {
            self.last_notification = revision;
            self.apply(change, revision);
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TurnTier {
    pub(crate) selected: Option<RequestedTier>,
    pub(crate) live_revision: u64,
    pub(crate) crossing_update: bool,
}

impl TurnTier {
    pub(crate) fn apply_live(
        &mut self,
        selected: Option<RequestedTier>,
        revision: u64,
        start_known: bool,
    ) {
        if revision >= self.live_revision {
            // An already captured model step is not changed by publication.
            self.crossing_update |= !start_known || self.selected != selected;
            self.live_revision = revision;
            self.selected = selected;
        } else if self.selected != selected {
            self.selected = None;
            self.crossing_update = true;
        }
    }
}
