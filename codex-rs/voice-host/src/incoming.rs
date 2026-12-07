//! Takes incoming Opus RTP before the upstream track queue, preserving network arrival time.
//! Packet and byte permits follow owned data through the consumer, not merely through this queue.
//! Stale or saturated media is discarded so a slow worker can resume with fresh speaker audio.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use rtc::interceptor::Interceptor;
use rtc::interceptor::NoopInterceptor;
use rtc::interceptor::Packet;
use rtc::interceptor::Registry;
use rtc::interceptor::Slot;
use rtc::interceptor::StreamInfo;
use rtc::interceptor::TaggedPacket;
use rtc::sansio;
use rtc::shared::error::Error;
use rtc::shared::marshal::Marshal;
use rtc::shared::marshal::MarshalSize;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;

const PACKETS: usize = 64;
const BYTES: usize = 2 * 1024 * 1024;
const PACKET_BYTES: usize = 64 * 1024;

struct State {
    epoch: AtomicU64,
    failed: AtomicBool,
    packets: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

pub(crate) struct ReceivedRtp {
    data: Vec<u8>,
    pub(crate) at: Instant,
    epoch: u64,
    _packet: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for ReceivedRtp {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

pub(crate) struct Incoming {
    state: Arc<State>,
    receiver: mpsc::Receiver<ReceivedRtp>,
}

pub(crate) struct Ingress {
    state: Arc<State>,
    sender: mpsc::Sender<ReceivedRtp>,
    stream: Option<u32>,
}

impl Incoming {
    pub(crate) fn new() -> (Self, Ingress) {
        let state = Arc::new(State {
            epoch: AtomicU64::new(/*v*/ 1),
            failed: AtomicBool::new(false),
            packets: Arc::new(Semaphore::new(/*permits*/ PACKETS)),
            bytes: Arc::new(Semaphore::new(/*permits*/ BYTES)),
        });
        let (sender, receiver) = mpsc::channel(/*buffer*/ PACKETS);
        let ingress = Ingress {
            state: state.clone(),
            sender,
            stream: None,
        };
        (Self { state, receiver }, ingress)
    }

    pub(crate) fn set_suppressed(&self, suppressed: bool) -> Result<(), &'static str> {
        let epoch = self.state.epoch.load(Ordering::Acquire);
        if (epoch % 2 == 1) != suppressed {
            self.state.epoch.store(
                epoch.checked_add(1).ok_or("audio epoch exhausted")?,
                Ordering::Release,
            );
        }
        Ok(())
    }

    pub(crate) fn take(&mut self) -> Result<Option<ReceivedRtp>, &'static str> {
        if self.state.failed.load(Ordering::Acquire) {
            return Err("incoming audio failed");
        }
        let epoch = self.state.epoch.load(Ordering::Acquire);
        for _ in 0..PACKETS {
            let Ok(packet) = self.receiver.try_recv() else {
                return Ok(None);
            };
            if epoch.is_multiple_of(2) && packet.epoch == epoch {
                if packet.at.elapsed() > Duration::from_secs(/*secs*/ 1) {
                    continue;
                }
                return Ok(Some(packet));
            }
        }
        Ok(None)
    }
}

/// Consume incoming media before the upstream track queue, and pass outbound packets through.
struct RtpSink<F> {
    receive: F,
    outbound: NoopInterceptor,
}

pub(crate) fn rtp_registry(
    receive: impl FnMut(rtc::rtp::Packet, Instant) + Send + Sync + 'static,
) -> Registry {
    Registry::new().with(
        Slot::JitterBuffer,
        RtpSink {
            receive,
            outbound: NoopInterceptor::new(),
        },
    )
}

impl<F: FnMut(rtc::rtp::Packet, Instant)> sansio::Protocol<TaggedPacket, TaggedPacket, ()>
    for RtpSink<F>
{
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, message: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtp(packet) = message.message.packet {
            (self.receive)(packet, message.now);
        }
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        None
    }

    fn handle_write(&mut self, message: TaggedPacket) -> Result<(), Self::Error> {
        self.outbound.handle_write(message)
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.outbound.poll_write()
    }
}

impl<F: FnMut(rtc::rtp::Packet, Instant) + Send + Sync> Interceptor for RtpSink<F> {
    fn bind_local_stream(&mut self, _: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
}

impl Ingress {
    pub(crate) fn into_registry(mut self) -> Registry {
        rtp_registry(move |packet, at| self.receive(packet, at))
    }

    fn receive(&mut self, packet: rtc::rtp::Packet, at: Instant) {
        let epoch = self.state.epoch.load(Ordering::Acquire);
        if epoch % 2 == 1 || self.state.failed.load(Ordering::Acquire) {
            return;
        }
        let size = packet.marshal_size();
        if size > PACKET_BYTES
            || packet.header.payload_type != crate::audio_track::OPUS_PAYLOAD_TYPE
            || self.stream.is_some_and(|ssrc| ssrc != packet.header.ssrc)
        {
            self.state.failed.store(true, Ordering::Release);
            return;
        }
        self.stream = Some(packet.header.ssrc);
        if at.elapsed() > Duration::from_secs(/*secs*/ 1) {
            return;
        }
        let Ok(packet_permit) = self.state.packets.clone().try_acquire_owned() else {
            return;
        };
        let Ok(bytes_permit) = self.state.bytes.clone().try_acquire_many_owned(size as u32) else {
            return;
        };
        let mut data = vec![0; size];
        if packet.marshal_to(&mut data).ok() != Some(size) {
            self.state.failed.store(true, Ordering::Release);
            return;
        }
        let _ = self.sender.try_send(ReceivedRtp {
            data,
            at,
            epoch,
            _packet: packet_permit,
            _bytes: bytes_permit,
        });
    }
}

#[cfg(test)]
#[path = "incoming_tests.rs"]
mod tests;
