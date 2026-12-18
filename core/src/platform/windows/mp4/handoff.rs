//! Only PNG opens the finish queue. Only a video thread bound to COM can submit.
use super::{FinishJob, FinishPart, IMFSinkWriter, ProbeError};
use super::super::video::FinishReply;
use crate::platform::windows::{com_apartment, ComApartment, pipeline::channel, still_png::FinishResult};
use std::{sync::Arc, time::Instant};

// SAFETY: this reference comes from the recording sink created and written
// in the process MTA. Both open and bind initialize that same MTA, rejecting
// an incompatible apartment. Their thread-local guards cannot be supplied by
// callers or moved to other threads. No concurrent access, Clone or Sync.
// Before submit (including Frames failure) the local job drops in Video.
// Only submit constructs Transfer. The private FIFO releases displaced and
// rejected requests synchronously in Video. Receiver drop closes then drains
// the accepted tail in PNG, even if an unbound sender outlives it. A racing
// push is either in that tail, evicted by Video or returned to the producer.
// Request fields drop in order, with no arbitrary callback on abandonment.
// Only service extracts the writer. Finalize, errors and unwind release it
// under the PNG guard. Neither port exposes requests or the underlying FIFO.
// The attempt keeps MF alive on both sides. Re-audit if FIFO teardown,
// apartment model, sink creation or reply ownership changes.
struct Transfer(IMFSinkWriter);
unsafe impl Send for Transfer {}

struct Request {
    writer: Transfer,
    part: FinishPart,
    reply: Reply,
}

enum Reply {
    Frames(FinishReply),
    #[cfg(test)]
    Fixture(std::sync::mpsc::Sender<FinishResult>),
}

impl Reply {
    fn deliver(self, result: FinishResult) {
        match self {
            Self::Frames(route) => route.deliver(result),
            #[cfg(test)]
            Self::Fixture(route) => assert!(route.send(result).is_ok()),
        }
    }
}

#[derive(Clone)]
pub(in crate::platform::windows) struct Sender(channel::Sender<Request>);

pub(in crate::platform::windows) struct VideoPort {
    finish: channel::Sender<Request>,
    _mta: ComApartment,
}

// Fields drop in declaration order. Receiver::drop closes and drains the FIFO
// before the thread's COM initialization is released, including on unwind.
pub(in crate::platform::windows) struct Receiver {
    queue: channel::Receiver<Request>,
    _mta: ComApartment,
}

pub(in crate::platform::windows) fn open(wake: Arc<channel::Wake>) -> Result<(Sender, Receiver), ProbeError> {
    let mta = com_apartment()?;
    let (send, queue) = channel::channel(wake);
    Ok((Sender(send), Receiver { queue, _mta: mta }))
}

impl Sender {
    pub(in crate::platform::windows) fn bind(self) -> Result<VideoPort, ProbeError> {
        Ok(VideoPort { finish: self.0, _mta: com_apartment()? })
    }
}

impl VideoPort {
    pub(in crate::platform::windows) fn finish_to(&self, job: FinishJob, route: FinishReply) {
        self.submit(job, Reply::Frames(route));
    }

    #[cfg(test)]
    pub(in crate::platform::windows) fn fixture(&self, job: FinishJob, route: std::sync::mpsc::Sender<FinishResult>) {
        self.submit(job, Reply::Fixture(route));
    }

    fn submit(&self, job: FinishJob, reply: Reply) {
        let FinishJob { writer, part: job } = job;
        let writer = Transfer(writer);
        #[cfg(feature = "dev-log")]
        {
            let mut job = job;
            let key = job.key;
            let prepared = job.offered;
            job.offered = Instant::now();
            let handoff_us = job.offered.duration_since(prepared).as_micros();
            let delivery = self.finish.send_counted(Request { writer, part: job, reply }, |lost| lost.part.key);
            let (outcome, lost) = match delivery {
                channel::Delivery::Queued => ("queued", None),
                channel::Delivery::Evicted(lost) => ("evicted", Some(lost)),
                channel::Delivery::Closed => ("closed", None),
            };
            crate::devlog::devlog!("mp4", "phase=send key={key:?} handoff_us={handoff_us} outcome={outcome} lost_finish_job={lost:?} transport={:?}", self.finish.counts());
        }
        #[cfg(not(feature = "dev-log"))]
        self.finish.send(Request { writer, part: job, reply });
    }
}

impl Receiver {
    pub(in crate::platform::windows) fn is_empty(&self) -> bool { self.queue.is_empty() }
    pub(in crate::platform::windows) fn is_drained(&self) -> bool { self.queue.is_drained() }
    #[cfg(feature = "dev-log")]
    pub(in crate::platform::windows) fn counts(&self) -> impl std::fmt::Debug { self.queue.counts() }

    pub(in crate::platform::windows) fn service(&mut self, deadline: impl FnMut() -> Option<Instant>,
        #[cfg(feature = "dev-log")] last_png: Option<(Instant, Instant)>,
        #[cfg(feature = "dev-log")] pending: usize,
    ) {
        if let Ok(Request { writer: Transfer(writer), part: job, reply }) = self.queue.try_recv() {
            #[cfg(feature = "dev-log")]
            {
                let received = Instant::now();
                let overlap = last_png.map(|(start, end)| end.saturating_duration_since(start.max(job.offered)).as_micros());
                crate::devlog::devlog!("mp4", "phase=received key={:?} queue_age_us={} last_png_overlap_us={overlap:?} pending_png={} transport={:?}",
                    job.key, received.saturating_duration_since(job.offered).as_micros(), pending, self.queue.counts());
            }
            reply.deliver(job.finish(writer, deadline));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_apartment_cannot_create_a_finish_queue() {
        let (sender, queue) = open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
        std::thread::spawn(move || {
            use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;
            let _sta = ComApartment::initialize(COINIT_APARTMENTTHREADED).unwrap();
            let Err(error) = open(Default::default()) else { panic!("STA accepted as MTA"); };
            assert_eq!(error.source.as_ref().map(|cause| cause.code().0), Some(0x80010106u32 as i32));
            let Err(error) = sender.bind() else { panic!("STA accepted for Video"); };
            assert_eq!(error.source.as_ref().map(|cause| cause.code().0), Some(0x80010106u32 as i32));
        }).join().unwrap();
        assert!(queue.is_drained());
    }

    #[test]
    fn only_video_senders_keep_the_finish_input_open() {
        let (images, _rows, _worker) = super::super::super::still_png::Worker::new(1);
        let (first, queue) = open(Default::default()).unwrap_or_else(|e| panic!("{e}"));
        let second = first.clone();
        let first = first.bind().unwrap_or_else(|e| panic!("{e}"));
        assert!(queue.is_empty() && !queue.is_drained());
        drop(first);
        assert!(!queue.is_drained());
        drop(second);
        assert!(queue.is_drained());
        drop(images);
    }
}
