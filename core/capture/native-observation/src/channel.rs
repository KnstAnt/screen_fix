//! Unnamed Windows input channel. One mapped endpoint per process.
//!
//! Commands and status return a slot after decoding. For evidence the reader
//! claims the oldest packet before decoding. On overflow the producer competes
//! for that same head. Only the winner owns the packet.

use std::{
    cell::UnsafeCell,
    io,
    mem::size_of,
    os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
    ptr::{NonNull, null},
    sync::atomic::{AtomicU32, AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release}},
};

use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        PAGE_READWRITE, UnmapViewOfFile,
    },
};

use screen_fix_protocol::ipc::{CoreToHelper, HelperToCore, MAX_PACKET_BYTES, PacketError};

const COMMAND_SLOTS: usize = 8;
// Cover one Raw Input batch and both hook batches. A power of two keeps
// slot indexing continuous when the shared read/write cursors wrap.
pub const EVIDENCE_SLOTS: usize = crate::input::MAX_POLL_RECORDS.next_power_of_two();
const LAYOUT_VERSION: u32 = 5;
const STATUS_SLOTS: usize = 4;

#[repr(C)]
struct Slot {
    length: u32,
    packet: [u8; MAX_PACKET_BYTES],
}

#[repr(C)]
struct Ring<const N: usize> {
    read: AtomicU32,
    write: AtomicU32,
    slots: [UnsafeCell<Slot>; N],
}

#[repr(C)]
struct Layout {
    version: AtomicU32,
    // Stop is independent of the command and evidence queue capacities.
    stop: AtomicU32,
    environment: AtomicU32,
    commands: Ring<COMMAND_SLOTS>,
    status: Ring<STATUS_SLOTS>,
    evidence: Evidence,
}

struct View(NonNull<Layout>);

impl View {
    fn open(mapping: BorrowedHandle<'_>) -> io::Result<Self> {
        // The handle denotes a page-file mapping, independently referenced by
        // its view after MapViewOfFile. The fixed view length checks its extent.
        let view = unsafe {
            MapViewOfFile(mapping.as_raw_handle(), FILE_MAP_WRITE, 0, 0, size_of::<Layout>())
        };
        let pointer = NonNull::new(view.Value.cast()).ok_or_else(io::Error::last_os_error)?;
        Ok(Self(pointer))
    }

    fn layout(&self) -> &Layout {
        // Page alignment exceeds Layout alignment. The mapping starts
        // zero-filled and all fields accept zero; only atomics and the slots'
        // interior cells are mutated for the entire lifetime of a view.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // This view is uniquely owned, independent of the mapping handle.
        unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.0.as_ptr().cast() }) };
    }
}

pub struct RecorderEndpoint {
    view: View,
    mapping: OwnedHandle,
    next: u64,
    evicted: u64,
}

// SAFETY: this endpoint uniquely owns its mapped view. Moving it transfers the
// sole recorder-side consumer. The Windows view and handle are process-local,
// and the peer communicates only through the ring's existing atomic protocol.
unsafe impl Send for RecorderEndpoint {}

pub struct HelperEndpoint(View, usize);

impl RecorderEndpoint {
    pub fn create() -> io::Result<Self> {
        // No name or writable file is associated with the mapping. The
        // launcher passes a duplicate exclusively through its handle list.
        let handle = unsafe {
            CreateFileMappingW(INVALID_HANDLE_VALUE, null(), PAGE_READWRITE, 0,
                size_of::<Layout>() as u32, null())
        };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mapping = unsafe { OwnedHandle::from_raw_handle(handle) };
        let view = View::open(mapping.as_handle())?;
        for (i, index) in view.layout().evidence.order.iter().enumerate() {
            index.store(i as u32, Relaxed);
        }
        view.layout().version.store(LAYOUT_VERSION, Release);
        Ok(Self { view, mapping, next: 0, evicted: 0 })
    }

    pub fn mapping_handle(&self) -> BorrowedHandle<'_> {
        self.mapping.as_handle()
    }

    pub fn configure(&mut self, record: &CoreToHelper) -> Result<bool, PacketError> {
        self.view.layout().commands.push(|bytes| record.encode(bytes))
    }

    pub fn receive_status(&mut self) -> Result<Option<HelperToCore>, PacketError> {
        self.view.layout().status.pop(HelperToCore::decode)
    }

    pub fn prefix(&self) -> Result<EvidencePrefix, PacketError> {
        self.view.layout().evidence.prefix()
    }

    pub fn available(&self) -> Result<usize, PacketError> {
        Ok(self.prefix()?.count)
    }

    pub fn evicted(&self) -> u64 { self.evicted }

    pub fn receive(&mut self) -> Result<Option<HelperToCore>, PacketError> {
        let prefix = self.prefix()?;
        self.receive_before(prefix)
    }

    pub fn receive_before(&mut self, prefix: EvidencePrefix) -> Result<Option<HelperToCore>, PacketError> {
        let ring = &self.view.layout().evidence;
        let Some((head, index)) = ring.claim(prefix)? else { return Ok(None); };
        self.evicted += head - self.next;
        self.next = head + 1;
        read_slot(ring.slots[index].get(), HelperToCore::decode).map(Some)
    }

    pub fn request_stop(&mut self) {
        self.view.layout().stop.store(1, Release);
    }

    pub fn notify_environment(&mut self, bits: u32) {
        self.view.layout().environment.fetch_or(bits, Release);
    }
}

impl HelperEndpoint {
    /// # Safety
    /// The handle must be the inherited channel from the recorder launch,
    /// with exactly one active helper endpoint and one recorder endpoint.
    pub unsafe fn attach(mapping: BorrowedHandle<'_>) -> io::Result<Self> {
        let view = View::open(mapping)?;
        if view.layout().version.load(Acquire) != LAYOUT_VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Input channel layout version differs."));
        }
        Ok(Self(view, EVIDENCE_SLOTS))
    }

    pub fn receive_configuration(&mut self) -> Result<Option<CoreToHelper>, PacketError> {
        self.0.layout().commands.pop(CoreToHelper::decode)
    }

    pub fn send_status(&mut self, record: &HelperToCore) -> Result<bool, PacketError> {
        if !matches!(record, HelperToCore::Ready(_) | HelperToCore::Failed(_)) {
            return Err(PacketError::InvalidRecord("Input IPC status requires readiness or failure."));
        }
        self.0.layout().status.push(|bytes| record.encode(bytes))
    }

    pub fn send(&mut self, record: &HelperToCore) -> Result<(), PacketError> {
        self.0.layout().evidence.push(record, &mut self.1)
    }

    pub fn stop_requested(&self) -> bool {
        self.0.layout().stop.load(Acquire) != 0
    }

    pub fn take_environment(&mut self) -> u32 {
        self.0.layout().environment.swap(0, Acquire)
    }
}

impl<const N: usize> Ring<N> {
    // Protocol invariant: a slot belongs to the producer between a returned
    // read cursor and its write-cursor publication, and to the consumer
    // between that publication and the read-cursor return. A faulty peer
    // process can still write the mapping at any time, so slot fields are
    // accessed only through raw-pointer volatile operations, never through a
    // reference (ARCH-2, I6). Records are encoded and decoded in local memory.
    fn push(&self, encode: impl FnOnce(&mut [u8]) -> Result<usize, PacketError>) -> Result<bool, PacketError> {
        let write = self.write.load(Relaxed);
        let occupied = write.wrapping_sub(self.read.load(Acquire));
        if occupied >= N as u32 {
            return if occupied == N as u32 {
                Ok(false)
            } else {
                Err(PacketError::InvalidCursor)
            };
        }
        let mut packet = [0_u8; MAX_PACKET_BYTES];
        let length = encode(&mut packet)?;
        let bytes = packet.get(..length).ok_or(PacketError::InvalidLength)?;
        let slot = self.slots[write as usize % N].get();
        write_slot(slot, bytes);
        packet.fill(0);
        self.write.store(write.wrapping_add(1), Release);
        Ok(true)
    }

    fn pop<T>(&self, decode: impl FnOnce(&[u8]) -> Result<T, PacketError>) -> Result<Option<T>, PacketError> {
        let read = self.read.load(Relaxed);
        let available = self.write.load(Acquire).wrapping_sub(read);
        if available == 0 {
            return Ok(None);
        }
        if available > N as u32 {
            return Err(PacketError::InvalidCursor);
        }
        let slot = self.slots[read as usize % N].get();
        let decoded = read_slot(slot, decode);
        self.read.store(read.wrapping_add(1), Release);
        decoded.map(Some)
    }
}

// Both transports copy through local memory. Never borrow a mapped payload.
// The caller owns the physical slot until the next cursor publication.
fn write_slot(slot: *mut Slot, bytes: &[u8]) {
    unsafe {
        let target = (&raw mut (*slot).packet).cast::<u8>();
        for (index, byte) in bytes.iter().enumerate() {
            target.add(index).write_volatile(*byte);
        }
        (&raw mut (*slot).length).write_volatile(bytes.len() as u32);
    }
}

fn read_slot<T>(slot: *mut Slot, decode: impl FnOnce(&[u8]) -> Result<T, PacketError>) -> Result<T, PacketError> {
    let mut packet = [0_u8; MAX_PACKET_BYTES];
    let length = unsafe { (&raw const (*slot).length).read_volatile() } as usize;
    let decoded = packet.get_mut(..length).ok_or(PacketError::InvalidLength).and_then(|bytes| {
        unsafe {
            let source = (&raw mut (*slot).packet).cast::<u8>();
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = source.add(index).read_volatile();
                // Clear consumed private evidence before returning the slot.
                source.add(index).write_volatile(0);
            }
        }
        let result = decode(bytes);
        bytes.fill(0);
        result
    });
    unsafe { (&raw mut (*slot).length).write_volatile(0) };
    decoded
}

// Low 48 bits are the absolute head. The upper bits identify the one packet
// owned by the reader (index + 1, zero initially). The next claim returns it.
// One spare storage slot permits a full FIFO even during that read.
const HEAD: u64 = (1 << 48) - 1;
const _: () = assert!(EVIDENCE_SLOTS + 1 <= u16::MAX as usize);

#[repr(C)]
struct Evidence {
    read: AtomicU64,
    write: AtomicU64,
    order: [AtomicU32; EVIDENCE_SLOTS],
    slots: [UnsafeCell<Slot>; EVIDENCE_SLOTS + 1],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvidencePrefix {
    end: u64,
    pub count: usize,
}

impl Evidence {
    fn prefix(&self) -> Result<EvidencePrefix, PacketError> {
        // Eviction can move the head during the snapshot. New arrivals are
        // never substituted for entries from before Start/Resume dispatch.
        let end = self.write.load(Acquire);
        let head = self.read.load(Acquire) & HEAD;
        let count = end.saturating_sub(head);
        if count > EVIDENCE_SLOTS as u64 { return Err(PacketError::InvalidCursor); }
        Ok(EvidencePrefix { end, count: count as usize })
    }

    fn push(&self, record: &HelperToCore, spare: &mut usize) -> Result<(), PacketError> {
        // A failed encoding must not displace a valid packet.
        let mut packet = [0; MAX_PACKET_BYTES];
        let length = record.encode(&mut packet)?;
        let bytes = packet.get(..length).ok_or(PacketError::InvalidLength)?;
        let tail = self.write.load(Relaxed);
        let mut state = self.read.load(Acquire);
        let used = tail.wrapping_sub(state & HEAD);
        if used > EVIDENCE_SLOTS as u64 || tail >= HEAD { return Err(PacketError::InvalidCursor); }
        if used == EVIDENCE_SLOTS as u64 {
            // A failed strong CAS means the sole consumer already made room.
            if let Err(current) = self.read.compare_exchange(state, state + 1, AcqRel, Acquire) {
                state = current;
            }
        }
        let cell = &self.order[tail as usize % EVIDENCE_SLOTS];
        let mut index = cell.load(Relaxed) as usize;
        if index > EVIDENCE_SLOTS { return Err(PacketError::InvalidCursor); }
        if state >> 48 == index as u64 + 1 {
            std::mem::swap(spare, &mut index);
            cell.store(index as u32, Relaxed);
        }
        let slot = self.slots[index].get();
        // Clear any private tail left by a longer, unread evicted packet.
        if used == EVIDENCE_SLOTS as u64 {
            unsafe {
                let old = (&raw const (*slot).length).read_volatile() as usize;
                let target = (&raw mut (*slot).packet).cast::<u8>();
                for i in length..old.min(MAX_PACKET_BYTES) { target.add(i).write_volatile(0); }
            }
        }
        write_slot(slot, bytes);
        packet.fill(0);
        self.write.store(tail + 1, Release);
        Ok(())
    }

    fn claim(&self, prefix: EvidencePrefix) -> Result<Option<(u64, usize)>, PacketError> {
        if prefix.end > self.write.load(Acquire) { return Err(PacketError::InvalidCursor); }
        let mut state = self.read.load(Acquire);
        loop {
            let head = state & HEAD;
            if head >= prefix.end { return Ok(None); }
            let index = self.order[head as usize % EVIDENCE_SLOTS].load(Relaxed) as usize;
            if index > EVIDENCE_SLOTS { return Err(PacketError::InvalidCursor); }
            let next = (head + 1) | ((index as u64 + 1) << 48);
            match self.read.compare_exchange(state, next, AcqRel, Acquire) {
                Ok(_) => return Ok(Some((head, index))),
                Err(newer) => state = newer, // Each eviction shortens this fixed prefix.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use screen_fix_protocol::{QpcTick, ipc::{Producer, ProducerProgress}};

    fn progress(i: usize) -> HelperToCore {
        HelperToCore::Progress(ProducerProgress {
            producer: Producer::KeyboardHook, before_qpc: QpcTick(i as i64),
        })
    }

    #[test]
    fn r17_ipc_claim_survives_multiple_wraps() {
        let reader = RecorderEndpoint::create().unwrap();
        let mut writer = unsafe { HelperEndpoint::attach(reader.mapping_handle()) }.unwrap();
        let ring = &reader.view.layout().evidence;
        let n = EVIDENCE_SLOTS;
        for i in 0..n { writer.send(&progress(i)).unwrap(); }
        // Suspend the reader exactly between claiming a packet and copying it.
        for round in 0..3 {
            let prefix = reader.prefix().unwrap();
            let (head, index) = ring.claim(prefix).unwrap().unwrap();
            assert_eq!(head, (round * 2 * n) as u64);
            for i in n..3*n { writer.send(&progress(round * 2 * n + i)).unwrap(); }
            assert_eq!(read_slot(ring.slots[index].get(), HelperToCore::decode).unwrap(), progress(head as usize));
            assert_eq!(ring.claim(prefix).unwrap(), None);
            assert_eq!(reader.available().unwrap(), n);
        }
    }

    #[test]
    fn r17_ipc_eviction_does_not_extend_prefix() {
        let mut reader = RecorderEndpoint::create().unwrap();
        let mut writer = unsafe { HelperEndpoint::attach(reader.mapping_handle()) }.unwrap();
        for i in 0..EVIDENCE_SLOTS { writer.send(&progress(i)).unwrap(); }
        let prefix = reader.prefix().unwrap();
        writer.send(&progress(EVIDENCE_SLOTS)).unwrap();
        for i in 1..EVIDENCE_SLOTS {
            assert_eq!(reader.receive_before(prefix).unwrap(), Some(progress(i)));
        }
        assert_eq!(reader.receive_before(prefix).unwrap(), None);
        assert_eq!(reader.evicted(), 1);
        assert_eq!(reader.receive().unwrap(), Some(progress(EVIDENCE_SLOTS)));
    }

    #[test]
    fn r17_ipc_concurrent_survivors_and_loss_count() {
        let mut reader = RecorderEndpoint::create().unwrap();
        let mut writer = unsafe { HelperEndpoint::attach(reader.mapping_handle()) }.unwrap();
        let n = EVIDENCE_SLOTS * 8;
        let worker = std::thread::spawn(move || {
            let mut last = 0;
            let mut seen = 0;
            while last < n {
                match reader.receive().unwrap() {
                    Some(HelperToCore::Progress(p)) => {
                        let i = p.before_qpc.0 as usize;
                        assert!(i > last && i <= n);
                        last = i;
                        seen += 1;
                    }
                    None if reader.view.layout().stop.load(Acquire) != 0 => {
                        if reader.available().unwrap() == 0 { break; }
                    }
                    None => std::thread::yield_now(),
                    _ => panic!("unexpected evidence"),
                }
            }
            assert_eq!(last, n);
            assert_eq!(seen + reader.evicted() as usize, n);
        });
        for i in 1..=n { writer.send(&progress(i)).unwrap(); }
        writer.0.layout().stop.store(1, Release);
        worker.join().unwrap();
    }
}
