use crate::app::action::Effect;
use crate::app::state::AppState;
use crate::infra::interactive_update::{InstallGate, ReadyToRestart, UpdatePhase, UpdateResult};
use crate::infra::updater::UpdateOffer;

#[derive(Clone, Debug)]
pub enum UpdatePanel {
    Confirm(UpdateOffer),
    Running {
        offer: UpdateOffer,
        gate: InstallGate,
        phase: UpdatePhase,
        started: std::time::Instant,
    },
    Failed {
        offer: UpdateOffer,
        error: String,
    },
    Ready(ReadyToRestart),
}

impl AppState {
    pub(crate) fn open_update_panel(&mut self) {
        if self.update_panel.is_none() {
            self.update_panel = self.update_offer.clone().map(UpdatePanel::Confirm);
        }
        self.update_panel_visible = self.update_panel.is_some();
        self.dirty = true;
    }

    pub(crate) fn update_primary(&mut self, effects: &mut Vec<Effect>) {
        match &self.update_panel {
            Some(UpdatePanel::Confirm(offer) | UpdatePanel::Failed { offer, .. }) => {
                let offer = offer.clone();
                let gate = InstallGate::default();
                self.update_panel = Some(UpdatePanel::Running {
                    offer: offer.clone(),
                    gate: gate.clone(),
                    phase: UpdatePhase::Check,
                    started: std::time::Instant::now(),
                });
                effects.push(Effect::StartUpdate { offer, gate });
            }
            Some(UpdatePanel::Ready(ready)) if !self.has_unsent_update_drafts() => {
                effects.push(Effect::RestartUpdated(ready.clone()));
            }
            _ => {}
        }
        self.dirty = true;
    }

    pub(crate) fn update_secondary(&mut self) {
        match &self.update_panel {
            Some(UpdatePanel::Running { gate, .. }) => {
                let _ = gate.cancel();
            }
            Some(UpdatePanel::Confirm(_)) => {
                self.update_panel_visible = false;
                self.update_panel = None;
            }
            _ => self.update_panel_visible = false,
        }
        self.dirty = true;
    }

    pub(crate) fn update_phase(&mut self, job: &InstallGate, phase: UpdatePhase) {
        if let Some(UpdatePanel::Running {
            gate,
            phase: current,
            ..
        }) = &mut self.update_panel
        {
            if gate.is_same(job) && !gate.cancelled() {
                *current = phase;
                self.dirty = true;
            }
        }
    }

    pub(crate) fn update_finished(&mut self, job: &InstallGate, result: UpdateResult) {
        let Some(UpdatePanel::Running { offer, gate, .. }) = &self.update_panel else {
            return;
        };
        if !gate.is_same(job) {
            return;
        }
        self.update_panel = match result {
            UpdateResult::Installed(ready) => Some(UpdatePanel::Ready(ready)),
            UpdateResult::Failed(error) => Some(UpdatePanel::Failed {
                offer: offer.clone(),
                error,
            }),
            UpdateResult::Cancelled => None,
        };
        self.update_panel_visible = self.update_panel.is_some();
        self.dirty = true;
    }

    pub fn has_unsent_update_drafts(&self) -> bool {
        self.chat_drafts
            .values()
            .any(|d| !d.text.trim().is_empty() || !d.images.is_empty())
    }

    /// An ordinary user quit can cancel a pre-commit job. A commit can't be
    /// interrupted by a shortcut; a hard OS kill remains outside our control.
    pub fn may_quit_for_update(&mut self) -> bool {
        let Some(UpdatePanel::Running { gate, .. }) = &self.update_panel else {
            return true;
        };
        if gate.cancel() || gate.cancelled() {
            return true;
        }
        self.update_panel_visible = true;
        self.dirty = true;
        false
    }

    pub(crate) fn is_update_committing(&self) -> bool {
        matches!(
            &self.update_panel,
            Some(UpdatePanel::Running { gate, .. }) if gate.committing()
        )
    }

    pub fn update_toast_visible(&self) -> bool {
        !self.update_panel_visible
            && (self.update_panel.is_some()
                || (!self.update_dismissed && self.update_offer.is_some()))
    }
}
