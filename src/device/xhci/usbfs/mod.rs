//! [`RealDevice`] implementation on top of the Linux usbfs interface.
//!
//! In contrast to a userspace USB driver library, this backend forwards the
//! guest's requests as unmodified as possible. Only the few standard requests
//! that change the device state the host kernel tracks (configuration,
//! alternate settings, endpoint halt) are turned into the respective usbfs
//! ioctls.

mod descriptors;
mod device;
mod sys;

use std::{collections::VecDeque, fmt::Debug, fs::File, future::Future, io, pin::Pin, sync::Arc};

use anyhow::anyhow;
use tokio::{runtime, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::device::xhci::{
    hotplug_endpoint_handle::BaseEndpointHandle,
    real_device::{RealDevice, Speed},
    real_endpoint_handle::{
        ControlRequestProcessingResult, InTrbProcessingResult, InTrbProcessingStatus,
        IsochPacketRequest, IsochPacketResult, IsochPacketStatus, OutTrbProcessingResult,
        OutTrbProcessingStatus, RealControlEndpointHandle, RealInEndpointHandle,
        RealIsochEndpointHandle, RealOutEndpointHandle,
    },
    usbrequest::UsbRequest,
};

pub use device::reset;
use device::{SubmittedUrb, UrbCompletion, UrbKind, UrbRequest, UrbStatus, UsbfsDevice};

#[derive(Debug)]
pub struct UsbfsRealDevice {
    device: Arc<UsbfsDevice>,
    reaper_cancel: CancellationToken,
    async_runtime: runtime::Handle,
}

impl UsbfsRealDevice {
    /// Take over a USB device from its opened usbfs device node.
    ///
    /// All interfaces of the active configuration are claimed; host kernel
    /// drivers bound to them are detached.
    pub fn new(file: File, async_runtime: runtime::Handle) -> anyhow::Result<Self> {
        // AsyncFd registration needs the runtime context.
        let _guard = async_runtime.enter();
        let device = Arc::new(UsbfsDevice::open(file)?);
        let reaper_cancel = CancellationToken::new();

        let reaper_device = device.clone();
        let cancel = reaper_cancel.clone();
        async_runtime.spawn(async move { reaper_device.run_reaper(cancel).await });

        Ok(Self {
            device,
            reaper_cancel,
            async_runtime,
        })
    }
}

impl Drop for UsbfsRealDevice {
    fn drop(&mut self) {
        // The reaper holds a reference to the device. Stopping it allows the
        // device (and its file descriptor) to go away once all endpoint
        // handles are gone.
        self.reaper_cancel.cancel();
    }
}

impl RealDevice for UsbfsRealDevice {
    type RCEH = UsbfsControlEndpointHandle;
    type RBIEH = UsbfsInEndpointHandle;
    type RBOEH = UsbfsOutEndpointHandle;
    type RIIEH = UsbfsInEndpointHandle;
    type RIOEH = UsbfsOutEndpointHandle;
    type RISOEH = UsbfsIsochEndpointHandle;

    fn speed(&self) -> Option<Speed> {
        self.device.speed()
    }

    fn control_endpoint_handle(&self) -> Self::RCEH {
        UsbfsControlEndpointHandle {
            device: self.device.clone(),
            async_runtime: self.async_runtime.clone(),
            pending: None,
        }
    }

    fn bulk_in_endpoint_handle(&self, endpoint_id: u8) -> Self::RBIEH {
        UsbfsInEndpointHandle {
            queue: UrbQueue::new(self.device.clone(), endpoint_id, UrbKind::Bulk),
        }
    }

    fn bulk_out_endpoint_handle(&self, endpoint_id: u8) -> Self::RBOEH {
        UsbfsOutEndpointHandle {
            queue: UrbQueue::new(self.device.clone(), endpoint_id, UrbKind::Bulk),
        }
    }

    fn interrupt_in_endpoint_handle(&self, endpoint_id: u8) -> Self::RIIEH {
        UsbfsInEndpointHandle {
            queue: UrbQueue::new(self.device.clone(), endpoint_id, UrbKind::Interrupt),
        }
    }

    fn interrupt_out_endpoint_handle(&self, endpoint_id: u8) -> Self::RIOEH {
        UsbfsOutEndpointHandle {
            queue: UrbQueue::new(self.device.clone(), endpoint_id, UrbKind::Interrupt),
        }
    }

    fn isoch_endpoint_handle(&self, endpoint_id: u8) -> Self::RISOEH {
        UsbfsIsochEndpointHandle {
            queue: UrbQueue::new(self.device.clone(), endpoint_id, UrbKind::Isochronous),
            direction_in: endpoint_id % 2 == 1,
            requested_lengths: VecDeque::new(),
        }
    }
}

const fn endpoint_id_to_address(endpoint_id: u8) -> u8 {
    // `endpoint_id / 2` yields the USB endpoint number, while the low bit of the
    // xHCI endpoint id distinguishes OUT (even) from IN (odd). Rotating right by
    // one moves that direction bit into the USB IN position (0x80) and leaves the
    // endpoint number in the low bits.
    endpoint_id.rotate_right(1)
}

// =====================================================================
// Control endpoint
// =====================================================================

/// Standard requests that need to go through the kernel instead of being
/// sent to the device directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KernelRequest {
    SetConfiguration(u8),
    SetInterface {
        interface: u8,
        alternate_setting: u8,
    },
    ClearEndpointHalt(u8),
}

mod request {
    pub const TYPE_STANDARD_DEVICE_OUT: u8 = 0x00;
    pub const TYPE_STANDARD_INTERFACE_OUT: u8 = 0x01;
    pub const TYPE_STANDARD_ENDPOINT_OUT: u8 = 0x02;
    pub const CLEAR_FEATURE: u8 = 0x01;
    pub const SET_CONFIGURATION: u8 = 0x09;
    pub const SET_INTERFACE: u8 = 0x0b;
    pub const FEATURE_ENDPOINT_HALT: u16 = 0;
}

impl KernelRequest {
    const fn classify(usb_request: &UsbRequest) -> Option<Self> {
        match (usb_request.request_type, usb_request.request) {
            (request::TYPE_STANDARD_DEVICE_OUT, request::SET_CONFIGURATION) => {
                Some(Self::SetConfiguration(usb_request.value as u8))
            }
            (request::TYPE_STANDARD_INTERFACE_OUT, request::SET_INTERFACE) => {
                Some(Self::SetInterface {
                    interface: usb_request.index as u8,
                    alternate_setting: usb_request.value as u8,
                })
            }
            (request::TYPE_STANDARD_ENDPOINT_OUT, request::CLEAR_FEATURE)
                if usb_request.value == request::FEATURE_ENDPOINT_HALT =>
            {
                Some(Self::ClearEndpointHalt(usb_request.index as u8))
            }
            _ => None,
        }
    }

    fn execute(self, device: &UsbfsDevice) -> io::Result<()> {
        match self {
            Self::SetConfiguration(value) => device.set_configuration(value),
            Self::SetInterface {
                interface,
                alternate_setting,
            } => device.set_interface(interface, alternate_setting),
            Self::ClearEndpointHalt(endpoint) => device.clear_halt(endpoint),
        }
    }
}

#[derive(Debug)]
enum PendingControl {
    Urb {
        urb: SubmittedUrb,
        direction_in: bool,
    },
    KernelRequest(JoinHandle<ControlRequestProcessingResult>),
    Done(ControlRequestProcessingResult),
}

#[derive(Debug)]
pub struct UsbfsControlEndpointHandle {
    device: Arc<UsbfsDevice>,
    async_runtime: runtime::Handle,
    pending: Option<PendingControl>,
}

const SETUP_PACKET_SIZE: usize = 8;

const fn control_result_from_status(status: UrbStatus) -> ControlRequestProcessingResult {
    match status {
        UrbStatus::Completed => ControlRequestProcessingResult::SuccessfulControlOut,
        UrbStatus::Stall => ControlRequestProcessingResult::Stall,
        UrbStatus::Disconnected => ControlRequestProcessingResult::Disconnect,
        UrbStatus::Cancelled | UrbStatus::Error(_) => {
            ControlRequestProcessingResult::TransactionError
        }
    }
}

fn control_result_from_io(result: &io::Result<()>) -> ControlRequestProcessingResult {
    match result {
        Ok(()) => ControlRequestProcessingResult::SuccessfulControlOut,
        // A real device stalls requests for nonexistent configurations or
        // alternate settings; the kernel reports these as EINVAL/ENOENT.
        Err(err) if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOENT)) => {
            ControlRequestProcessingResult::Stall
        }
        Err(err) => control_result_from_status(UrbStatus::from_io_error(err)),
    }
}

impl UsbfsControlEndpointHandle {
    fn submit_urb(&self, request: &UsbRequest) -> PendingControl {
        let direction_in = request.request_type & 0x80 != 0;
        let length = if direction_in {
            u16::try_from(request.length).unwrap_or_else(|_| {
                warn!("Control IN request with more than 64 KiB data; truncating");
                u16::MAX
            })
        } else {
            u16::try_from(request.data.len()).unwrap_or(u16::MAX)
        };

        let mut buffer = Vec::with_capacity(SETUP_PACKET_SIZE + usize::from(length));
        buffer.push(request.request_type);
        buffer.push(request.request);
        buffer.extend_from_slice(&request.value.to_le_bytes());
        buffer.extend_from_slice(&request.index.to_le_bytes());
        buffer.extend_from_slice(&length.to_le_bytes());
        if direction_in {
            buffer.resize(SETUP_PACKET_SIZE + usize::from(length), 0);
        } else {
            buffer.extend_from_slice(&request.data[..usize::from(length)]);
        }

        let urb_request = UrbRequest {
            kind: UrbKind::Control,
            endpoint: 0,
            buffer,
            iso_packet_lengths: vec![],
        };
        match self.device.submit(urb_request) {
            Ok(urb) => PendingControl::Urb { urb, direction_in },
            Err(err) => {
                debug!("Failed to submit control URB: {err}");
                PendingControl::Done(control_result_from_status(UrbStatus::from_io_error(&err)))
            }
        }
    }
}

impl RealControlEndpointHandle for UsbfsControlEndpointHandle {
    type TrbCompletionFuture<'a> =
        Pin<Box<dyn Future<Output = anyhow::Result<ControlRequestProcessingResult>> + Send + 'a>>;

    fn submit_control_request(&mut self, request: UsbRequest) -> anyhow::Result<()> {
        if self.pending.is_some() {
            return Err(anyhow!(
                "control request submitted while another one is pending"
            ));
        }

        let pending = match KernelRequest::classify(&request) {
            Some(kernel_request) => {
                let device = self.device.clone();
                // These ioctls block until the device answered.
                PendingControl::KernelRequest(self.async_runtime.spawn_blocking(move || {
                    control_result_from_io(&kernel_request.execute(&device))
                }))
            }
            None => self.submit_urb(&request),
        };
        self.pending = Some(pending);

        Ok(())
    }

    fn next_completion(&mut self) -> Self::TrbCompletionFuture<'_> {
        Box::pin(async {
            // Leave the pending request in place while waiting, so that it can
            // still be cancelled if this future gets dropped.
            let result = match self.pending.as_mut() {
                None => return Err(anyhow!("next_completion without pending control request")),
                Some(PendingControl::Done(result)) => result.clone(),
                Some(PendingControl::KernelRequest(handle)) => handle.await?,
                Some(PendingControl::Urb { urb, direction_in }) => {
                    match (&mut urb.completion).await {
                        Err(_) => ControlRequestProcessingResult::Disconnect,
                        Ok(UrbCompletion {
                            status: UrbStatus::Completed,
                            actual_length,
                            buffer,
                            ..
                        }) if *direction_in => {
                            let end = (SETUP_PACKET_SIZE + actual_length).min(buffer.len());
                            ControlRequestProcessingResult::SuccessfulControlIn(
                                buffer[SETUP_PACKET_SIZE..end].to_vec(),
                            )
                        }
                        Ok(completion) => control_result_from_status(completion.status),
                    }
                }
            };
            self.pending = None;

            Ok(result)
        })
    }
}

impl BaseEndpointHandle for UsbfsControlEndpointHandle {
    type CompletionFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

    fn cancel(&mut self) -> Self::CompletionFuture<'_> {
        Box::pin(async {
            match self.pending.take() {
                Some(PendingControl::Urb { urb, .. }) => {
                    self.device.discard(urb.id);
                    let _ = urb.completion.await;
                }
                // Cannot be interrupted; wait for the kernel to finish.
                Some(PendingControl::KernelRequest(handle)) => {
                    let _ = handle.await;
                }
                Some(PendingControl::Done(_)) | None => {}
            }

            Ok(())
        })
    }
}

// =====================================================================
// Bulk and interrupt endpoints
// =====================================================================

#[derive(Debug)]
enum InFlight {
    Submitted(SubmittedUrb),
    /// Submission failed; the error is reported in order with the completions.
    Failed(UrbStatus),
}

/// URBs submitted on one endpoint, completed in submission order.
#[derive(Debug)]
struct UrbQueue {
    device: Arc<UsbfsDevice>,
    endpoint_address: u8,
    kind: UrbKind,
    in_flight: VecDeque<InFlight>,
}

impl UrbQueue {
    const fn new(device: Arc<UsbfsDevice>, endpoint_id: u8, kind: UrbKind) -> Self {
        Self {
            device,
            endpoint_address: endpoint_id_to_address(endpoint_id),
            kind,
            in_flight: VecDeque::new(),
        }
    }

    fn submit(&mut self, buffer: Vec<u8>, iso_packet_lengths: Vec<u32>) {
        let request = UrbRequest {
            kind: self.kind,
            endpoint: self.endpoint_address,
            buffer,
            iso_packet_lengths,
        };
        let entry = match self.device.submit(request) {
            Ok(urb) => InFlight::Submitted(urb),
            Err(err) => {
                debug!(
                    "Failed to submit URB on endpoint {:#x}: {err}",
                    self.endpoint_address
                );
                InFlight::Failed(UrbStatus::from_io_error(&err))
            }
        };
        self.in_flight.push_back(entry);
    }

    /// Wait for the oldest URB. Cancel-safe: if the future is dropped, the
    /// URB stays queued.
    async fn next(&mut self) -> anyhow::Result<UrbCompletion> {
        let completion = match self.in_flight.front_mut() {
            None => return Err(anyhow!("waiting for completion without submitted URB")),
            Some(InFlight::Submitted(urb)) => (&mut urb.completion)
                .await
                .unwrap_or_else(|_| UrbCompletion::failed(UrbStatus::Disconnected)),
            Some(InFlight::Failed(status)) => UrbCompletion::failed(*status),
        };
        self.in_flight.pop_front();

        Ok(completion)
    }

    async fn cancel_all(&mut self) -> anyhow::Result<()> {
        for entry in &self.in_flight {
            if let InFlight::Submitted(urb) = entry {
                self.device.discard(urb.id);
            }
        }
        while !self.in_flight.is_empty() {
            self.next().await?;
        }

        Ok(())
    }
}

const fn determine_buffer_size(guest_transfer_length: usize, max_packet_size: usize) -> usize {
    if max_packet_size == 0 {
        guest_transfer_length
    } else if guest_transfer_length <= max_packet_size {
        max_packet_size
    } else {
        guest_transfer_length.div_ceil(max_packet_size) * max_packet_size
    }
}

#[derive(Debug)]
pub struct UsbfsInEndpointHandle {
    queue: UrbQueue,
}

const fn in_status(status: UrbStatus) -> InTrbProcessingStatus {
    match status {
        UrbStatus::Completed => InTrbProcessingStatus::Success,
        UrbStatus::Stall => InTrbProcessingStatus::Stall,
        UrbStatus::Disconnected => InTrbProcessingStatus::Disconnect,
        UrbStatus::Cancelled | UrbStatus::Error(_) => InTrbProcessingStatus::TransactionError,
    }
}

impl RealInEndpointHandle for UsbfsInEndpointHandle {
    type TrbCompletionFuture<'a> =
        Pin<Box<dyn Future<Output = anyhow::Result<InTrbProcessingResult>> + Send + 'a>>;

    fn submit(&mut self, length: usize) -> anyhow::Result<()> {
        // The device may always send full packets. Request a multiple of the
        // packet size, so that a full packet never overflows the buffer.
        let max_packet_size = self
            .queue
            .device
            .endpoint_descriptor(self.queue.endpoint_address)
            .map_or(0, |endpoint| endpoint.packet_size());
        let size = determine_buffer_size(length, max_packet_size);
        self.queue.submit(vec![0; size], vec![]);

        Ok(())
    }

    fn next_completion(&mut self) -> Self::TrbCompletionFuture<'_> {
        Box::pin(async {
            let UrbCompletion {
                status,
                actual_length,
                mut buffer,
                ..
            } = self.queue.next().await?;
            buffer.truncate(actual_length);

            Ok(InTrbProcessingResult {
                status: in_status(status),
                data: buffer,
            })
        })
    }
}

impl BaseEndpointHandle for UsbfsInEndpointHandle {
    type CompletionFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

    fn cancel(&mut self) -> Self::CompletionFuture<'_> {
        Box::pin(self.queue.cancel_all())
    }
}

#[derive(Debug)]
pub struct UsbfsOutEndpointHandle {
    queue: UrbQueue,
}

const fn out_status(status: UrbStatus) -> OutTrbProcessingStatus {
    match status {
        UrbStatus::Completed => OutTrbProcessingStatus::Success,
        UrbStatus::Stall => OutTrbProcessingStatus::Stall,
        UrbStatus::Disconnected => OutTrbProcessingStatus::Disconnect,
        UrbStatus::Cancelled | UrbStatus::Error(_) => OutTrbProcessingStatus::TransactionError,
    }
}

impl RealOutEndpointHandle for UsbfsOutEndpointHandle {
    type TrbCompletionFuture<'a> =
        Pin<Box<dyn Future<Output = anyhow::Result<OutTrbProcessingResult>> + Send + 'a>>;

    fn submit(&mut self, data: Vec<u8>) -> anyhow::Result<()> {
        self.queue.submit(data, vec![]);

        Ok(())
    }

    fn next_completion(&mut self) -> Self::TrbCompletionFuture<'_> {
        Box::pin(async {
            let completion = self.queue.next().await?;

            Ok(OutTrbProcessingResult {
                status: out_status(completion.status),
                length: completion.actual_length,
            })
        })
    }
}

impl BaseEndpointHandle for UsbfsOutEndpointHandle {
    type CompletionFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

    fn cancel(&mut self) -> Self::CompletionFuture<'_> {
        Box::pin(self.queue.cancel_all())
    }
}

// =====================================================================
// Isochronous endpoints
// =====================================================================

#[derive(Debug)]
pub struct UsbfsIsochEndpointHandle {
    queue: UrbQueue,
    direction_in: bool,
    /// Requested packet lengths of each URB in the queue; the kernel places
    /// the data of each packet at the offset given by the preceding lengths.
    requested_lengths: VecDeque<Vec<usize>>,
}

/// Map the status of one packet of an iso URB, given the URB's overall status.
const fn isoch_packet_status(urb: UrbStatus, packet: UrbStatus) -> IsochPacketStatus {
    match (urb, packet) {
        (UrbStatus::Disconnected, _) | (_, UrbStatus::Disconnected) => {
            IsochPacketStatus::Disconnect
        }
        (UrbStatus::Completed | UrbStatus::Cancelled, UrbStatus::Completed) => {
            IsochPacketStatus::Success
        }
        // Packets of a discarded URB that were not transferred anymore.
        (UrbStatus::Cancelled, _) => IsochPacketStatus::Cancelled,
        _ => IsochPacketStatus::TransactionError,
    }
}

impl RealIsochEndpointHandle for UsbfsIsochEndpointHandle {
    type CompletionFuture<'a> =
        Pin<Box<dyn Future<Output = anyhow::Result<Vec<IsochPacketResult>>> + Send + 'a>>;

    fn submit(&mut self, packets: Vec<IsochPacketRequest>) {
        let lengths: Vec<usize> = packets.iter().map(|packet| packet.length).collect();
        let total_length = lengths.iter().sum();
        let buffer = if self.direction_in {
            vec![0; total_length]
        } else {
            let mut buffer = Vec::with_capacity(total_length);
            for packet in packets {
                buffer.extend_from_slice(&packet.data);
            }
            buffer
        };
        let iso_packet_lengths = lengths
            .iter()
            .map(|&length| u32::try_from(length).unwrap_or(u32::MAX))
            .collect();

        self.queue.submit(buffer, iso_packet_lengths);
        self.requested_lengths.push_back(lengths);
    }

    fn next_completion(&mut self) -> Self::CompletionFuture<'_> {
        Box::pin(async {
            let completion = self.queue.next().await?;
            let lengths = self.requested_lengths.pop_front().unwrap_or_default();

            let mut offset = 0;
            let results = lengths
                .iter()
                .enumerate()
                .map(|(i, &length)| {
                    let packet = completion.iso_packets.get(i);
                    let packet_status = packet.map_or(completion.status, |p| p.status);
                    let status = isoch_packet_status(completion.status, packet_status);
                    let actual_length = match status {
                        IsochPacketStatus::Success => {
                            packet.map_or(0, |p| p.actual_length.min(length))
                        }
                        _ => 0,
                    };
                    let data = if self.direction_in {
                        completion
                            .buffer
                            .get(offset..offset + actual_length)
                            .unwrap_or_default()
                            .to_vec()
                    } else {
                        vec![]
                    };
                    offset += length;

                    IsochPacketResult {
                        status,
                        actual_length,
                        data,
                    }
                })
                .collect();

            Ok(results)
        })
    }

    fn in_flight(&self) -> usize {
        self.queue.in_flight.len()
    }

    fn cancel_all(&mut self) {
        for entry in &self.queue.in_flight {
            if let InFlight::Submitted(urb) = entry {
                self.queue.device.discard(urb.id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(request_type: u8, request: u8, value: u16, index: u16) -> UsbRequest {
        UsbRequest {
            request_type,
            request,
            value,
            index,
            ..Default::default()
        }
    }

    #[test]
    fn classify_kernel_requests() {
        assert_eq!(
            KernelRequest::classify(&request(0x00, 0x09, 2, 0)),
            Some(KernelRequest::SetConfiguration(2))
        );
        assert_eq!(
            KernelRequest::classify(&request(0x01, 0x0b, 1, 3)),
            Some(KernelRequest::SetInterface {
                interface: 3,
                alternate_setting: 1
            })
        );
        assert_eq!(
            KernelRequest::classify(&request(0x02, 0x01, 0, 0x81)),
            Some(KernelRequest::ClearEndpointHalt(0x81))
        );
        // GET_DESCRIPTOR, SET_FEATURE(ENDPOINT_HALT), class requests are forwarded
        assert_eq!(
            KernelRequest::classify(&request(0x80, 0x06, 0x100, 0)),
            None
        );
        assert_eq!(KernelRequest::classify(&request(0x02, 0x03, 0, 0x81)), None);
        assert_eq!(KernelRequest::classify(&request(0x21, 0x0b, 1, 3)), None);
    }

    #[test]
    fn buffer_size() {
        assert_eq!(determine_buffer_size(13, 64), 64);
        assert_eq!(determine_buffer_size(65, 64), 128);
        assert_eq!(determine_buffer_size(512, 512), 512);
        assert_eq!(determine_buffer_size(13, 0), 13);
    }

    #[test]
    fn endpoint_address() {
        assert_eq!(endpoint_id_to_address(2), 0x01);
        assert_eq!(endpoint_id_to_address(3), 0x81);
        assert_eq!(endpoint_id_to_address(30), 0x0f);
    }
}
