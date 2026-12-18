//! Capture owns the lock and mapping. Only the disjoint write destination
//! crosses the CPU queue. Video receives the finished immutable allocation.
use super::*;
use super::super::pixels::Rows;

pub(in crate::platform::windows) struct Locked {
    buffer: Option<IMFMediaBuffer>,
    length: u32,
}

pub(in crate::platform::windows) struct Target(*mut u8);
// SAFETY: single move, no interface or read access. The only caller of copy
// holds Locked locally or through PendingCopy until the CPU reply closes.
unsafe impl Send for Target {}

impl Locked {
    pub(in crate::platform::windows) fn allocate(rows: &Rows) -> Result<(Self, Target), ProbeError> {
        #[cfg(feature = "dev-log")]
        let _alloc = super::super::gpu_diagnostics::Cpu::new("video_alloc");
        let length = u32::try_from(rows.byte_len()).map_err(|_| unavailable("NV12 input too large"))?;
        let buffer = mf::buffer(length, 0)?;
        #[cfg(feature = "dev-log")]
        drop(_alloc);
        #[cfg(feature = "dev-log")]
        let _lock = super::super::gpu_diagnostics::Cpu::new("video_lock");
        let mut data = std::ptr::null_mut();
        let mut capacity = 0;
        stage(unsafe { buffer.Lock(&mut data, Some(&mut capacity), None) }, "Lock NV12 download")?;
        let lock = Self { buffer: Some(buffer), length };
        if data.is_null() || capacity < length { return Err(unavailable("Invalid NV12 download capacity")); }
        Ok((lock, Target(data)))
    }

    // Safety: every byte must have been written and the writer retired.
    pub(in crate::platform::windows) unsafe fn finish(mut self, written: Written,
        #[cfg(feature = "dev-log")] ready: Instant,
    ) -> Result<Arc<Frame>, ProbeError> {
        debug_assert_eq!(written.bytes, self.length as usize);
        #[cfg(feature = "dev-log")]
        let _unlock = super::super::gpu_diagnostics::Cpu::new("video_unlock_length");
        let buffer = self.buffer.take().unwrap();
        stage(unsafe { buffer.Unlock() }, "Unlock NV12 download")?;
        stage(unsafe { buffer.SetCurrentLength(self.length) }, "Set packed NV12 size")?;
        #[cfg(feature = "dev-log")]
        drop(_unlock);
        Ok(Arc::new(Frame { buffer, length: self.length, lease: Arc::new(()),
            #[cfg(feature = "dev-log")] ready }))
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() { let _ = unsafe { buffer.Unlock() }; }
    }
}

pub(in crate::platform::windows) struct Written {
    pub bytes: usize,
    #[cfg(all(test, feature = "dev-log"))] pub chunks: usize,
}

impl Target {
    // Safety: use only with the original mapped rows and live exclusive lock.
    pub(in crate::platform::windows) unsafe fn copy(self, rows: Rows) -> Written {
        #[cfg(feature = "dev-log")]
        let _copy = super::super::gpu_diagnostics::Cpu::new("video_rows");
        let rows = rows.into_copy_chunks();
        let written = Written { bytes: rows.byte_len(),
            #[cfg(all(test, feature = "dev-log"))] chunks: rows.fixture_height() };
        unsafe { rows.copy_to(self.0); }
        written
    }
}

pub(in crate::platform::windows) struct Frame {
    buffer: IMFMediaBuffer,
    pub(in crate::platform::windows) length: u32,
    lease: Arc<()>,
    #[cfg(feature = "dev-log")] pub(super) ready: Instant,
}
// SAFETY: only MF system-memory buffers created above, unlocked and immutable.
// Capture and the sole video submitter are in the process MTA. Only video
// creates views, never while a preceding sample owns a lease. Other owners
// hold/drop Arc references only, including the MF release callback. No public
// interface access and no mutation of the native allocation after publication.
unsafe impl Send for Frame {}
unsafe impl Sync for Frame {}

impl Frame {
    pub(super) fn busy(&self) -> bool { Arc::strong_count(&self.lease) != 1 }

    pub(super) fn submission(&self) -> Result<(IMFMediaBuffer, Arc<()>), ProbeError> {
        debug_assert!(!self.busy());
        Ok((mf::buffer_view(&self.buffer, self.length)?, self.lease.clone()))
    }

    #[cfg(all(test, feature = "dev-log"))]
    pub(super) fn comparison_view(&self, wrapped: bool) -> Result<IMFMediaBuffer, ProbeError> {
        if !wrapped { return Ok(self.buffer.clone()); }
        mf::buffer_view(&self.buffer, self.length)
    }

    #[cfg(all(test, feature = "dev-log"))]
    pub(in crate::platform::windows) fn verify(&self, bytes: &[u8]) {
        assert!(!self.busy());
        super::mf_input::verify(&self.buffer, bytes);
    }
}
