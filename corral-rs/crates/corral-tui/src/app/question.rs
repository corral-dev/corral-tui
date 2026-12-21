//! Controller state for the docked Chat-mode interactive Question Card.
//!
//! Consumes typed [`PendingPrompt`] entries produced by `corral_core::questions`
//! and builds [`QuestionAnswerInput`] payloads for native delivery.

use corral_core::questions::{is_answerable_runtime, PendingPrompt, QuestionAnswerInput};
use std::collections::HashMap;

#[derive(Clone, Debug, Default)]
pub struct QuestionPanelState {
    pub prompts: Vec<PendingPrompt>,
    pub active_idx: usize,
    pub option_cursor: usize,
    pub selected_options: HashMap<String, Vec<String>>,
    pub custom_answers: HashMap<String, String>,
    pub editing_custom: bool,
    pub submitting: bool,
    pub collapsed: bool,
    pub status_notice: Option<String>,
    pub scroll_offset: usize,
}

impl QuestionPanelState {
    pub fn is_active(&self) -> bool {
        !self.prompts.is_empty()
    }

    pub fn request_id(&self) -> Option<&str> {
        self.prompts.first().map(|p| p.request_id.as_str())
    }

    pub fn blocks_input(&self) -> bool {
        self.prompts.iter().any(|p| p.blocks_input)
    }

    pub fn active_prompt(&self) -> Option<&PendingPrompt> {
        self.prompts.get(self.active_idx)
    }

    pub fn can_answer_runtime(runtime: &str) -> bool {
        is_answerable_runtime(&runtime.to_ascii_lowercase())
    }

    pub fn clear(&mut self) {
        self.prompts.clear();
        self.active_idx = 0;
        self.option_cursor = 0;
        self.selected_options.clear();
        self.custom_answers.clear();
        self.editing_custom = false;
        self.submitting = false;
        self.collapsed = false;
        self.status_notice = None;
        self.scroll_offset = 0;
    }

    /// Reconciles freshly loaded prompts with any in-progress user selections.
    ///
    /// Preserves selections, cursor, custom text, and collapsed state when the
    /// active `request_id` is unchanged; resets completely when empty or rotated.
    pub fn sync_prompts(&mut self, incoming: Vec<PendingPrompt>) {
        if incoming.is_empty() {
            self.clear();
            return;
        }
        let next_req = incoming[0].request_id.as_str();
        let same_req = self.request_id() == Some(next_req);
        if !same_req {
            self.clear();
            self.prompts = incoming;
            return;
        }
        self.prompts = incoming;
        if self.active_idx >= self.prompts.len() {
            self.active_idx = self.prompts.len().saturating_sub(1);
        }
        if let Some(q) = self.prompts.get(self.active_idx) {
            let max_row = if q.allow_custom {
                q.options.len()
            } else {
                q.options.len().saturating_sub(1)
            };
            if self.option_cursor > max_row {
                self.option_cursor = max_row;
            }
            if !q.allow_custom {
                self.editing_custom = false;
            }
        }
    }

    pub fn is_question_answered(&self, q: &PendingPrompt) -> bool {
        let has_selected = self
            .selected_options
            .get(&q.question_id)
            .is_some_and(|v| !v.is_empty());
        if has_selected {
            return true;
        }
        if q.custom_needs_choice {
            return false;
        }
        self.custom_answers
            .get(&q.question_id)
            .is_some_and(|t| !t.trim().is_empty())
    }

    pub fn answered_count(&self) -> usize {
        self.prompts
            .iter()
            .filter(|q| self.is_question_answered(q))
            .count()
    }

    pub fn can_submit(&self) -> bool {
        !self.submitting
            && self.is_active()
            && self.prompts.iter().all(|q| self.is_question_answered(q))
    }

    pub fn is_option_selected(&self, question_id: &str, opt_id: &str) -> bool {
        self.selected_options
            .get(question_id)
            .is_some_and(|v| v.iter().any(|s| s == opt_id))
    }

    pub fn select_option(&mut self, q_idx: usize, opt_id: &str) {
        let Some(q) = self.prompts.get(q_idx) else {
            return;
        };
        let qid = q.question_id.clone();
        let multi = q.multi_select;
        if self.active_idx != q_idx {
            self.active_idx = q_idx;
            self.scroll_offset = 0;
        }
        if let Some(pos) = q.options.iter().position(|o| o.id == opt_id) {
            self.option_cursor = pos;
        }
        let entry = self.selected_options.entry(qid).or_default();
        if multi {
            if let Some(pos) = entry.iter().position(|s| s == opt_id) {
                entry.remove(pos);
            } else {
                entry.push(opt_id.to_string());
            }
        } else {
            entry.clear();
            entry.push(opt_id.to_string());
        }
        self.editing_custom = false;
        self.status_notice = None;
    }

    pub fn set_step(&mut self, q_idx: usize) {
        if self.prompts.is_empty() {
            return;
        }
        self.active_idx = q_idx.min(self.prompts.len() - 1);
        self.option_cursor = 0;
        self.editing_custom = false;
        self.scroll_offset = 0;
        self.status_notice = None;
    }

    pub fn next_step(&mut self) {
        if self.prompts.is_empty() {
            return;
        }
        let next = (self.active_idx + 1) % self.prompts.len();
        self.set_step(next);
    }

    pub fn prev_step(&mut self) {
        if self.prompts.is_empty() {
            return;
        }
        let len = self.prompts.len();
        let prev = (self.active_idx + len - 1) % len;
        self.set_step(prev);
    }

    pub fn move_option_cursor(&mut self, delta: isize) {
        let Some(q) = self.prompts.get(self.active_idx) else {
            return;
        };
        let rows = q.options.len() + usize::from(q.allow_custom);
        if rows == 0 {
            return;
        }
        let cur = self.option_cursor.min(rows - 1) as isize;
        let next = (cur + delta).rem_euclid(rows as isize) as usize;
        self.option_cursor = next;
    }

    pub fn current_custom_text(&self) -> &str {
        self.active_prompt()
            .and_then(|q| self.custom_answers.get(&q.question_id))
            .map(String::as_str)
            .unwrap_or("")
    }

    pub fn insert_custom_char(&mut self, ch: char) {
        let Some(q) = self.active_prompt() else {
            return;
        };
        if !q.allow_custom {
            return;
        }
        let qid = q.question_id.clone();
        let entry = self.custom_answers.entry(qid).or_default();
        if entry.chars().count() < 4000 {
            entry.push(ch);
        }
        self.status_notice = None;
    }

    pub fn insert_custom_str(&mut self, text: &str) {
        let Some(q) = self.active_prompt() else {
            return;
        };
        if !q.allow_custom {
            return;
        }
        let qid = q.question_id.clone();
        let entry = self.custom_answers.entry(qid).or_default();
        let mut count = entry.chars().count();
        for ch in text.chars() {
            if count >= 4000 {
                break;
            }
            let normalized = if ch == '\r' || ch == '\n' {
                ' '
            } else if ch.is_control() {
                continue;
            } else {
                ch
            };
            entry.push(normalized);
            count += 1;
        }
        self.status_notice = None;
    }

    pub fn backspace_custom(&mut self) {
        let Some(q) = self.active_prompt() else {
            return;
        };
        let qid = q.question_id.clone();
        if let Some(entry) = self.custom_answers.get_mut(&qid) {
            entry.pop();
        }
        self.status_notice = None;
    }

    pub fn build_answers(&self) -> Vec<QuestionAnswerInput> {
        self.prompts
            .iter()
            .map(|q| QuestionAnswerInput {
                question_id: q.question_id.clone(),
                selected: self
                    .selected_options
                    .get(&q.question_id)
                    .cloned()
                    .unwrap_or_default(),
                text: self
                    .custom_answers
                    .get(&q.question_id)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default(),
            })
            .collect()
    }

    pub fn mark_blocked_notice(&mut self, msg: String) {
        self.collapsed = false;
        self.status_notice = Some(msg);
    }

    /// Applies the backend outcome returned by `corral_core::questions::answer`.
    ///
    /// Returns a user-facing toast/status message when one should be surfaced.
    pub fn apply_answer_result(
        &mut self,
        status: &str,
        detail: Option<&str>,
        sent_msg: &str,
        stale_msg: &str,
    ) -> Option<String> {
        self.submitting = false;
        match status {
            "delivered" => {
                self.clear();
                Some(sent_msg.to_string())
            }
            "stale" => {
                self.clear();
                let msg = detail
                    .filter(|d| !d.trim().is_empty())
                    .unwrap_or(stale_msg)
                    .to_string();
                Some(msg)
            }
            _ => {
                let msg = detail
                    .filter(|d| !d.trim().is_empty())
                    .unwrap_or("Failed to submit answer")
                    .to_string();
                self.status_notice = Some(msg.clone());
                Some(msg)
            }
        }
    }
}
