//! Metadata selection on the shared CPU download thread.
use std::{collections::{HashMap, VecDeque}, sync::{Arc, Weak, mpsc::{Receiver, SyncSender, sync_channel}}};
use crate::{capture::frame::FrameMetadata, protocol::{FrameId, MonitorId, SessionTimeUs}};
use super::{native::FrameHistory, pipeline::{channel, Notify, Event}, readback::Pixels,
    still_time::{self, Adjustment, Interval, Missing}};

pub(super) struct Candidate {
    pub id: FrameId,
    pub pixels: Option<Arc<Pixels>>,
}
pub(super) enum Choice { Quiet { run: Option<(Candidate, FrameId)>, awaiting_score: Option<FrameId> }, SkipObservation, Frame(Candidate), AwaitNext(Option<FrameId>) }
pub(super) type Reply = Receiver<Result<Choice, Missing>>;
pub(super) type Input = channel::Sender<Message>;

pub(super) enum Message {
    Frame { previous: Option<FrameId>, metadata: FrameMetadata },
    Select(Request),
    Ready(FrameId, Weak<Pixels>),
    Change(FrameId, Option<f64>),
}

#[derive(Clone, Copy)]
pub(super) enum Query { Pair(Adjustment, (u32, u32)), Latest(SessionTimeUs), Observe(SessionTimeUs), Next(SessionTimeUs), Final(SessionTimeUs), Start(SessionTimeUs), Quiet(SessionTimeUs, Option<(FrameId, FrameId)>) }

pub(super) fn final_frame(frame: &FrameMetadata, scope: Interval, cutoff: SessionTimeUs) -> bool {
    frame.covered() && frame.geometry.id == scope.geometry && frame.id.epoch == scope.capture
        && frame.admission == scope.admission && frame.source_t_us < cutoff && frame.recv_t_us < cutoff
}

pub(super) struct Request {
    first: Option<FrameId>,
    last: Option<FrameId>,
    compacted: bool,
    interval: Interval,
    query: Query,
    before: Option<SyncSender<Result<Choice, Missing>>>,
    seen: Option<SyncSender<Result<Choice, Missing>>>,
    notify: Notify,
}

impl Drop for Request {
    fn drop(&mut self) {
        // Disconnect both tickets before waking their owner on eviction/close.
        drop(self.before.take());
        drop(self.seen.take());
        self.notify.publish(Event::Gpu);
    }
}

pub(super) fn pair(input: &Input, notify: Notify, history: &FrameHistory, interval: Interval,
    adjustment: Adjustment, refresh: (u32, u32)) -> (Reply, Reply) {
    let (b, before) = sync_channel(1);
    let (s, seen) = sync_channel(1);
    input.send(Message::Select(Request {
        first: history.records.front().map(|r| r.metadata.id),
        last: history.records.back().map(|r| r.metadata.id),
        compacted: history.last_evicted.is_some(), interval, query: Query::Pair(adjustment, refresh),
        before: Some(b), seen: Some(s), notify,
    }));
    (before, seen)
}

pub(super) fn single(input: &Input, notify: Notify, history: &FrameHistory, interval: Interval,
    query: Query) -> Reply {
    let (tx, reply) = sync_channel(1);
    input.send(Message::Select(Request {
        first: history.records.front().map(|r| r.metadata.id),
        last: history.records.back().map(|r| r.metadata.id),
        compacted: history.last_evicted.is_some(), interval, query,
        before: Some(tx), seen: None, notify,
    }));
    reply
}

#[derive(Default)]
pub(super) struct History {
    monitors: HashMap<MonitorId, VecDeque<FrameMetadata>>,
    changes: HashMap<FrameId, Option<f64>>,
    observed: HashMap<MonitorId, FrameId>,
    copied: HashMap<FrameId, Weak<Pixels>>,
}

impl History {
    pub fn receive(&mut self, msg: Message) {
        match msg {
            Message::Change(id, score) => {
                if self.monitors.get(&id.monitor).is_some_and(|records| records.iter().any(|r| r.id == id)) {
                    self.changes.insert(id, score);
                }
            }
            Message::Ready(id, pixels) => {
                self.copied.retain(|_, prior| prior.strong_count() != 0);
                self.copied.insert(id, pixels);
            }
            Message::Frame { previous, metadata } => {
                let records = self.monitors.entry(metadata.id.monitor).or_default();
                if previous.is_none() || records.back().map(|r| r.id) != previous {
                    for old in records.drain(..) { self.changes.remove(&old.id); }
                }
                if records.len() == super::native::RECORDS && let Some(old) = records.pop_front() { self.changes.remove(&old.id); }
                records.push_back(metadata);
            }
            Message::Select(mut request) => {
                let records = self.monitors.get(&request.interval.geometry.monitor);
                let suffix = records.filter(|r| request.last.is_some() && r.back().map(|f| f.id) == request.last);
                let compacted = request.compacted || request.last.is_some() &&
                    suffix.and_then(|r| r.front()).map(|r| r.id) != request.first;
                let records = suffix.into_iter().flat_map(|records| records.iter().rev());
                let candidate = |id| Choice::Frame(Candidate { id, pixels: self.copied.get(&id).and_then(Weak::upgrade) });
                let (primary, secondary) = match request.query {
                    Query::Pair(adjustment, refresh) => {
                        let pair = still_time::preceding_records(records.map(|f| (f.id, f)), compacted,
                            request.interval, adjustment, refresh);
                        (pair.before.map(candidate), Some(pair.seen.map(candidate)))
                    }
                    Query::Quiet(after, mut run) => {
                        let lost = request.last.is_some() && suffix.and_then(|r| r.front()).map(|r| r.id) != request.first;
                        let mut awaiting_score = None;
                        for frame in records.rev().filter(|f| request.interval.contains(f) && f.source_t_us > after) {
                            let score = self.changes.get(&frame.id);
                            match super::stills::quiet_step(run.map(|(_, last)| last), frame.id, score.is_some(), score.copied().flatten()) {
                                super::stills::QuietStep::AlreadyExamined => {}
                                super::stills::QuietStep::AwaitScore => { awaiting_score = Some(frame.id); break; }
                                super::stills::QuietStep::Extend => {
                                    if let Some((_, last)) = &mut run { *last = frame.id; }
                                }
                                super::stills::QuietStep::Restart => run = Some((frame.id, frame.id)),
                            }
                        }
                        let result = if lost { Err(Missing::HistoryLost) } else {
                            Ok(Choice::Quiet { run: run.map(|(id, last)| (Candidate {
                                id, pixels: self.copied.get(&id).and_then(Weak::upgrade)
                            }, last)), awaiting_score })
                        };
                        (result, None)
                    }
                    Query::Observe(cutoff) => {
                        let found = records.filter(|f| request.interval.contains(f) && f.source_t_us < cutoff).next();
                        let result = match found {
                            Some(f) if self.observed.insert(f.id.monitor, f.id) != Some(f.id) => Ok(candidate(f.id)),
                            None if request.last.is_some() && suffix.and_then(|r| r.front()).map(|r| r.id) != request.first =>
                                Err(Missing::HistoryLost),
                            _ => Ok(Choice::SkipObservation),
                        };
                        (result, None)
                    }
                    Query::Latest(cutoff) => {
                        let missing = if compacted && suffix.and_then(|r| r.front()).map(|r| r.id) != request.first {
                            Missing::HistoryLost
                        } else { Missing::NoEligibleFrame };
                        let chosen = records.filter(|f| request.interval.contains(f) && f.source_t_us < cutoff)
                            .map(|f| f.id).next().ok_or(missing);
                        (chosen.map(candidate), None)
                    }
                    Query::Start(at) => {
                        let lost = request.last.is_some() && suffix.and_then(|r| r.front()).map(|r| r.id) != request.first;
                        let chosen = if lost { Err(Missing::HistoryLost) } else {
                            Ok(records.rev().find(|frame| frame.covered() && frame.geometry.id == request.interval.geometry
                                && frame.admission == request.interval.admission && frame.source_t_us >= at)
                                .map_or(Choice::AwaitNext(request.last), |frame| candidate(frame.id)))
                        };
                        (chosen, None)
                    }
                    Query::Final(cutoff) => {
                        let lost = request.last.is_some() && suffix.and_then(|r| r.front()).map(|r| r.id) != request.first;
                        let missing = if lost { Missing::HistoryLost } else { Missing::NoEligibleFrame };
                        let chosen = records.filter(|f| final_frame(f, request.interval, cutoff)).map(|f| f.id).next();
                        (chosen.map(candidate).ok_or(missing), None)
                    }
                    Query::Next(end) => {
                        let lost_prefix = request.last.is_some() && suffix.and_then(|r| r.front()).map(|r| r.id) != request.first;
                        let first_known = suffix.and_then(|r| r.front());
                        let lost = lost_prefix && first_known.is_none_or(|f| f.source_t_us > end);
                        let chosen = if lost { Err(Missing::HistoryLost) } else {
                            Ok(records.rev().find(|f| request.interval.contains(f) && f.source_t_us > end)
                                .map_or(Choice::AwaitNext(request.last), |f| candidate(f.id)))
                        };
                        (chosen, None)
                    }
                };
                if let Some(tx) = request.before.take() { let _ = tx.try_send(primary); }
                if let Some((tx, choice)) = request.seen.take().zip(secondary) { let _ = tx.try_send(choice); }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::SessionTimeUs;

    #[test]
    fn final_selection_excludes_a_frame_received_at_closure() {
        let first = super::super::readback::fixture_pixels(1).metadata.clone();
        let second = super::super::readback::fixture_pixels(2).metadata.clone();
        let last = super::super::readback::fixture_pixels(3).metadata.clone();
        let mut history = History::default();
        for (previous, frame) in [(None, &first), (Some(first.id), &second), (Some(second.id), &last)] {
            history.receive(Message::Frame { previous, metadata: frame.clone() });
        }
        let interval = Interval { geometry: first.geometry.id, capture: first.id.epoch,
            admission: first.admission, elevated_visit: first.elevated_visit() };
        for (cutoff, expected) in [(last.source_t_us, second.id), (last.recv_t_us, second.id),
            (SessionTimeUs(last.recv_t_us.0 + 1), last.id)] {
            let (before, received) = sync_channel(1);
            history.receive(Message::Select(Request {
                first: Some(first.id), last: Some(last.id), compacted: false, interval,
                query: Query::Final(cutoff), before: Some(before), seen: None, notify: Notify::default(),
            }));
            assert!(matches!(received.try_recv(), Ok(Ok(Choice::Frame(chosen))) if chosen.id == expected));
        }
    }

    #[test]
    fn next_requires_the_first_strict_successor_in_a_proven_history() {
        let first = super::super::readback::fixture_pixels(1).metadata.clone();
        let second = super::super::readback::fixture_pixels(2).metadata.clone();
        let third = super::super::readback::fixture_pixels(3).metadata.clone();
        let mut history = History::default();
        let select = |history: &mut History, end| {
            let (send, receive) = sync_channel(1);
            history.receive(Message::Select(Request {
                first: Some(first.id), last: Some(third.id), compacted: false,
                interval: Interval { geometry: first.geometry.id, capture: first.id.epoch,
                    admission: first.admission, elevated_visit: first.elevated_visit() },
                query: Query::Next(end), before: Some(send), seen: None, notify: Notify::default(),
            }));
            receive.try_recv().unwrap()
        };
        for (previous, frame) in [(None, &first), (Some(first.id), &second), (Some(second.id), &third)] {
            history.receive(Message::Frame { previous, metadata: frame.clone() });
        }
        assert!(matches!(select(&mut history, first.source_t_us), Ok(Choice::Frame(c)) if c.id == second.id));
        assert!(matches!(select(&mut history, third.source_t_us), Ok(Choice::AwaitNext(Some(id))) if id == third.id));

        // Omit the middle metadata message. A later source cannot stand in for it.
        history.receive(Message::Frame { previous: None, metadata: first.clone() });
        history.receive(Message::Frame { previous: Some(second.id), metadata: third.clone() });
        assert!(matches!(select(&mut history, first.source_t_us), Err(Missing::HistoryLost)));
        assert!(matches!(select(&mut history, third.source_t_us), Ok(Choice::AwaitNext(Some(id))) if id == third.id));
    }

    #[test]
    fn lost_metadata_does_not_substitute_an_older_source() {
        let first = super::super::readback::fixture_pixels(1).metadata.clone();
        let skipped = super::super::readback::fixture_pixels(2).metadata.clone();
        let last = Arc::new(super::super::readback::fixture_pixels(3));
        let mut history = History::default();
        history.receive(Message::Frame { previous: None, metadata: first.clone() });
        history.receive(Message::Frame { previous: Some(skipped.id), metadata: last.metadata.clone() });
        history.receive(Message::Ready(last.metadata.id, Arc::downgrade(&last)));
        let query = |history: &mut History, at| {
            let (before, b) = sync_channel(1);
            let (seen, s) = sync_channel(1);
            history.receive(Message::Select(Request {
                first: Some(first.id), last: Some(last.metadata.id), compacted: false,
                interval: Interval { geometry: first.geometry.id, capture: first.id.epoch,
                    admission: first.admission, elevated_visit: first.elevated_visit() },
                query: Query::Pair(Adjustment::from_receipt(SessionTimeUs(at), None).unwrap(), (100, 1)), before: Some(before), seen: Some(seen), notify: Notify::default(),
            }));
            (b.try_recv().unwrap(), s.try_recv().unwrap())
        };
        let (before, seen) = query(&mut history, 150_001);
        let Choice::Frame(chosen) = before.unwrap() else { panic!("expected the last frame") };
        assert!(Arc::ptr_eq(&chosen.pixels.unwrap(), &last));
        assert!(matches!(seen, Err(Missing::HistoryLost)));
        let (before, _) = query(&mut history, 150_000);
        assert!(matches!(before, Err(Missing::HistoryLost)));
    }
}
