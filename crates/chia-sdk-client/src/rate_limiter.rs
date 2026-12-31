use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use chia_protocol::{Message, ProtocolMessageTypes};

use crate::{RateLimit, RateLimits};

/// Tracks the messages sent or received in the current period, and checks them against
/// [`RateLimits`].
///
/// It's modeled after the rate limiter that full nodes use. [`Peer`](crate::Peer) uses one to limit its
/// outgoing messages, so that the full node doesn't disconnect it for spamming.
///
/// # Example
///
/// ```
/// use chia_protocol::{Message, ProtocolMessageTypes};
/// use chia_sdk_client::{RateLimit, RateLimiter, V2_RATE_LIMITS};
///
/// let mut rate_limits = V2_RATE_LIMITS.clone();
/// rate_limits
///     .tx
///     .insert(ProtocolMessageTypes::SendTransaction, RateLimit::new(2.0, 1024.0, None));
///
/// // A period this long never resets, which keeps the example deterministic.
/// let mut limiter = RateLimiter::new(false, u64::MAX, 1.0, rate_limits);
/// let message = Message {
///     msg_type: ProtocolMessageTypes::SendTransaction,
///     id: None,
///     data: vec![0; 100].into(),
/// };
///
/// // Only two of these messages are allowed per period.
/// assert!(limiter.handle_message(&message));
/// assert!(limiter.handle_message(&message));
/// assert!(!limiter.handle_message(&message));
/// ```
#[derive(Debug, Clone)]
pub struct RateLimiter {
    incoming: bool,
    reset_seconds: u64,
    period: u64,
    message_counts: HashMap<ProtocolMessageTypes, f64>,
    message_cumulative_sizes: HashMap<ProtocolMessageTypes, f64>,
    limit_factor: f64,
    non_tx_count: f64,
    non_tx_size: f64,
    rate_limits: RateLimits,
}

impl RateLimiter {
    /// Creates a rate limiter.
    ///
    /// * `incoming` is whether it's used for received messages. If so, messages that exceed
    ///   the limits are still counted, otherwise they aren't since they won't be sent.
    /// * `reset_seconds` is the length of each period. The counts are reset whenever the
    ///   current Unix time enters a new multiple of it.
    /// * `limit_factor` is the fraction of each limit that's allowed.
    /// * `rate_limits` are the limits to check against.
    ///
    /// # Panics
    ///
    /// Panics if `reset_seconds` is `0`.
    pub fn new(
        incoming: bool,
        reset_seconds: u64,
        limit_factor: f64,
        rate_limits: RateLimits,
    ) -> Self {
        Self {
            incoming,
            reset_seconds,
            period: time() / reset_seconds,
            message_counts: HashMap::new(),
            message_cumulative_sizes: HashMap::new(),
            limit_factor,
            non_tx_count: 0.0,
            non_tx_size: 0.0,
            rate_limits,
        }
    }

    fn limits(&self, kind: ProtocolMessageTypes) -> (RateLimit, bool) {
        if let Some(limit) = self.rate_limits.tx.get(&kind) {
            (*limit, false)
        } else if let Some(limit) = self.rate_limits.other.get(&kind) {
            (*limit, true)
        } else {
            (self.rate_limits.default_settings, false)
        }
    }

    pub(crate) fn exceeds_size_limits(&self, message: &Message) -> bool {
        let Ok(size) = u32::try_from(message.data.len()) else {
            return true;
        };
        let size = f64::from(size);
        let (limit, non_tx) = self.limits(message.msg_type);
        size > limit.max_size
            || size > total_size(limit) * self.limit_factor
            || (non_tx && size > self.rate_limits.non_tx_max_total_size * self.limit_factor)
    }

    /// Records a message and returns whether it's within the rate limits.
    ///
    /// A message that's rejected doesn't count towards the limits unless the limiter is for
    /// incoming messages.
    ///
    /// # Panics
    ///
    /// Panics if the message data is larger than [`u32::MAX`] bytes.
    pub fn handle_message(&mut self, message: &Message) -> bool {
        let size: u32 = message.data.len().try_into().expect("Message too large");
        let size = f64::from(size);
        let period = time() / self.reset_seconds;

        if self.period != period {
            self.period = period;
            self.message_counts.clear();
            self.message_cumulative_sizes.clear();
            self.non_tx_count = 0.0;
            self.non_tx_size = 0.0;
        }

        let new_message_count = self.message_counts.get(&message.msg_type).unwrap_or(&0.0) + 1.0;
        let new_cumulative_size = self
            .message_cumulative_sizes
            .get(&message.msg_type)
            .unwrap_or(&0.0)
            + size;
        let mut new_non_tx_count = self.non_tx_count;
        let mut new_non_tx_size = self.non_tx_size;

        let passed = 'checker: {
            let (limits, non_tx) = self.limits(message.msg_type);
            if non_tx {
                new_non_tx_count += 1.0;
                new_non_tx_size += size;

                if new_non_tx_count > self.rate_limits.non_tx_frequency * self.limit_factor {
                    break 'checker false;
                }

                if new_non_tx_size > self.rate_limits.non_tx_max_total_size * self.limit_factor {
                    break 'checker false;
                }
            }

            let max_total_size = total_size(limits);

            if new_message_count > limits.frequency * self.limit_factor {
                break 'checker false;
            }

            if size > limits.max_size {
                break 'checker false;
            }

            if new_cumulative_size > max_total_size * self.limit_factor {
                break 'checker false;
            }

            true
        };

        if self.incoming || passed {
            *self.message_counts.entry(message.msg_type).or_default() = new_message_count;
            *self
                .message_cumulative_sizes
                .entry(message.msg_type)
                .or_default() = new_cumulative_size;
            self.non_tx_count = new_non_tx_count;
            self.non_tx_size = new_non_tx_size;
        }

        passed
    }
}

fn total_size(limit: RateLimit) -> f64 {
    limit
        .max_total_size
        .unwrap_or(limit.frequency * limit.max_size)
}

fn time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Time went backwards")
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::V2_RATE_LIMITS;

    #[test]
    fn scaled_size_budgets_include_the_boundary() {
        let kind = ProtocolMessageTypes::RequestPeers;
        for (per_type, combined) in [(62.0, 200.0), (200.0, 62.0)] {
            let mut limits = V2_RATE_LIMITS.clone();
            limits.tx.remove(&kind);
            limits
                .other
                .insert(kind, RateLimit::new(10.0, 100.0, Some(per_type)));
            limits.non_tx_max_total_size = combined;
            let limiter = RateLimiter::new(false, 60, 0.5, limits);
            let message = |size| Message {
                msg_type: kind,
                id: None,
                data: vec![0; size].into(),
            };
            assert!(!limiter.exceeds_size_limits(&message(31)));
            assert!(limiter.exceeds_size_limits(&message(32)));
        }
    }
}
