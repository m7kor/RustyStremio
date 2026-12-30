use std::collections::{HashSet, VecDeque};

use crate::ffi::MpvClient;

pub(super) const ADD_SUBTITLE_COMMAND_REPLY_ID: u64 = 1;
pub(super) const ADD_SUBTITLE_ADDON_REPLY_BASE: u64 = 1 << 31;
pub(super) const ADD_SUBTITLE_TRACKED_REPLY_BASE: u64 = 1 << 32;
const MAX_IN_FLIGHT_ADDON_SUBTITLES: usize = 8;

pub(super) fn subtitle_add_mode(select: bool) -> &'static str {
    if select { "select" } else { "auto" }
}

pub(super) fn subtitle_add_reply_id(request_id: Option<u64>) -> u64 {
    request_id.map_or(ADD_SUBTITLE_COMMAND_REPLY_ID, |id| {
        ADD_SUBTITLE_TRACKED_REPLY_BASE.saturating_add(id)
    })
}

pub(super) fn abort_subtitle_commands(client: &MpvClient, in_flight: &mut HashSet<u64>) {
    client.abort_async_command(ADD_SUBTITLE_COMMAND_REPLY_ID);
    for reply_id in in_flight.drain() {
        client.abort_async_command(reply_id);
    }
}

pub(super) struct PendingAddonSubtitle {
    pub(super) url: String,
    pub(super) mode: &'static str,
    pub(super) title: String,
    pub(super) language: String,
}

#[derive(Default)]
pub(super) struct AddonSubtitleQueue {
    pending: VecDeque<PendingAddonSubtitle>,
    in_flight: HashSet<u64>,
    next_seq: u64,
}

impl AddonSubtitleQueue {
    pub(super) fn enqueue(&mut self, item: PendingAddonSubtitle, client: &MpvClient) {
        self.pending.push_back(item);
        self.drain(client);
    }

    pub(super) fn on_reply(&mut self, reply_id: u64, client: &MpvClient) -> bool {
        if self.in_flight.remove(&reply_id) {
            self.drain(client);
            true
        } else {
            false
        }
    }

    fn drain(&mut self, client: &MpvClient) {
        while self.in_flight.len() < MAX_IN_FLIGHT_ADDON_SUBTITLES {
            let Some(item) = self.pending.pop_front() else {
                break;
            };
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1) % (ADD_SUBTITLE_ADDON_REPLY_BASE - 1);
            let reply_id = ADD_SUBTITLE_ADDON_REPLY_BASE + seq;
            match client.command_async(
                reply_id,
                &["sub-add", &item.url, item.mode, &item.title, &item.language],
            ) {
                Ok(()) => {
                    self.in_flight.insert(reply_id);
                }
                Err(error) => {
                    tracing::warn!(%error, title = %item.title, "failed to enqueue addon subtitle");
                }
            }
        }
    }

    pub(super) fn cancel_all(&mut self, client: &MpvClient) {
        self.pending.clear();
        for reply_id in self.in_flight.drain() {
            client.abort_async_command(reply_id);
        }
    }
}

pub(super) fn is_addon_subtitle_reply_id(reply_id: u64) -> bool {
    (ADD_SUBTITLE_ADDON_REPLY_BASE..ADD_SUBTITLE_TRACKED_REPLY_BASE).contains(&reply_id)
}
