//! Fair mode keeps the waiting list itself in playback order. Queue pages,
//! numbered removals and exports therefore all see the same list.

use std::collections::{BTreeMap, VecDeque};

use super::{GuildPlayer, PlayerError};

impl GuildPlayer {
    pub(super) fn set_fair(&mut self, enabled: bool, channel: u64) -> Result<(), PlayerError> {
        if self.voice_channel_id != Some(channel) {
            return Err(PlayerError::NotConnected);
        }
        if enabled && self.shuffle {
            return Err(PlayerError::ShuffleActive);
        }
        self.fair = enabled;
        self.rotate_requesters();
        Ok(())
    }

    pub(super) fn require_manual_order(&self) -> Result<(), PlayerError> {
        if self.fair {
            Err(PlayerError::FairOrder)
        } else {
            Ok(())
        }
    }

    pub(super) fn rotate_requesters(&mut self) {
        if !self.fair || self.pending.len() < 2 {
            return;
        }
        let playing = self.current.as_ref().map(|item| item.requested_by);
        let mut turns = VecDeque::new();
        let mut groups = BTreeMap::new();
        for item in self.pending.drain(..) {
            let user = item.requested_by;
            let group = groups.entry(user).or_insert_with(VecDeque::new);
            if group.is_empty() && Some(user) != playing {
                turns.push_back(user);
            }
            group.push_back(item);
        }
        // The current requester has already had a turn in this round.
        if let Some(user) = playing
            && groups.contains_key(&user)
        {
            turns.push_back(user);
        }
        while let Some(user) = turns.pop_front() {
            let group = groups.get_mut(&user).expect("a turn has a requester");
            self.pending
                .push_back(group.pop_front().expect("a turn has a track"));
            if !group.is_empty() {
                turns.push_back(user);
            }
        }
    }
}
