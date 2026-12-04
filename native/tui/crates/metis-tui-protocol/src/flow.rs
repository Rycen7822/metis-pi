use std::collections::VecDeque;

use crate::messages::{Message, ResetRequiredPayload, WireEnvelope};
use crate::types::{Lane, ResetReason, SnapshotKey};

#[derive(Debug, Clone)]
pub struct QueuedFrame {
    pub envelope: WireEnvelope,
    pub encoded_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Enqueued,
    ResetTriggered { dropped_through_seq: Option<u64> },
}

/// Dual-lane credit-governed outbound scheduler.
/// Control lane always drains ahead of data lane and maintains a reserved credit budget.
/// Data lane enforces credit + queue ceiling and emits explicit ResetRequired instead of
/// silently dropping text or growing without bound.
#[derive(Debug)]
pub struct DualLaneScheduler {
    control_credit: usize,
    data_credit: usize,
    max_data_queue_bytes: usize,
    control_queue: VecDeque<QueuedFrame>,
    data_queue: VecDeque<QueuedFrame>,
    data_queued_bytes: usize,
    data_in_reset: bool,
    data_reset_pending: Option<ResetRequiredPayload>,
}

impl DualLaneScheduler {
    pub fn new(control_credit: usize, data_credit: usize, max_data_queue_bytes: usize) -> Self {
        Self {
            control_credit,
            data_credit,
            max_data_queue_bytes,
            control_queue: VecDeque::new(),
            data_queue: VecDeque::new(),
            data_queued_bytes: 0,
            data_in_reset: false,
            data_reset_pending: None,
        }
    }

    pub fn grant_credit(&mut self, lane: &Lane, bytes: u32) {
        let delta = bytes as usize;
        match lane {
            Lane::Control => self.control_credit = self.control_credit.saturating_add(delta),
            Lane::Data => self.data_credit = self.data_credit.saturating_add(delta),
            Lane::Unknown(_) => {}
        }
    }

    pub fn available_credit(&self, lane: &Lane) -> usize {
        match lane {
            Lane::Control => self.control_credit,
            Lane::Data => self.data_credit,
            Lane::Unknown(_) => 0,
        }
    }

    pub fn enqueue(
        &mut self,
        envelope: WireEnvelope,
        encoded_bytes: usize,
        latest_snapshot: Option<SnapshotKey>,
    ) -> EnqueueOutcome {
        if envelope.lane == Lane::Control {
            self.control_queue.push_back(QueuedFrame { envelope, encoded_bytes });
            return EnqueueOutcome::Enqueued;
        }
        if self.data_in_reset
            || self.data_queued_bytes.saturating_add(encoded_bytes) > self.max_data_queue_bytes
        {
            let dropped_through_seq = envelope
                .seq
                .or_else(|| self.data_queue.back().and_then(|f| f.envelope.seq));
            self.data_queue.clear();
            self.data_queued_bytes = 0;
            if !self.data_in_reset {
                self.data_in_reset = true;
                self.data_reset_pending = Some(ResetRequiredPayload {
                    lane: Lane::Data,
                    reason: ResetReason::SlowConsumer,
                    latest_snapshot,
                    dropped_through_seq,
                });
            }
            return EnqueueOutcome::ResetTriggered { dropped_through_seq };
        }
        self.data_queued_bytes += encoded_bytes;
        self.data_queue.push_back(QueuedFrame { envelope, encoded_bytes });
        EnqueueOutcome::Enqueued
    }

    pub fn clear_data_reset(&mut self) {
        self.data_in_reset = false;
        self.data_reset_pending = None;
    }

    pub fn is_data_in_reset(&self) -> bool {
        self.data_in_reset
    }

    /// Pops the next frame ready to transmit, strictly prioritizing control over data.
    pub fn pop_next(&mut self) -> Option<WireEnvelope> {
        if let Some(front) = self.control_queue.front()
            && self.control_credit >= front.encoded_bytes
        {
            let item = self.control_queue.pop_front()?;
            self.control_credit -= item.encoded_bytes;
            return Some(item.envelope);
        }
        if let Some(reset) = self.data_reset_pending.take() {
            return Some(WireEnvelope::control(None, None, Message::ResetRequired(reset)));
        }
        if let Some(front) = self.data_queue.front()
            && self.data_credit >= front.encoded_bytes
        {
            let item = self.data_queue.pop_front()?;
            self.data_credit -= item.encoded_bytes;
            self.data_queued_bytes = self.data_queued_bytes.saturating_sub(item.encoded_bytes);
            return Some(item.envelope);
        }
        None
    }

    pub fn pending_control_len(&self) -> usize {
        self.control_queue.len()
    }

    pub fn pending_data_len(&self) -> usize {
        self.data_queue.len()
    }
}
