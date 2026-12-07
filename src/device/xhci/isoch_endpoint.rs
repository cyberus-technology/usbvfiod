//! Worker for isochronous endpoints.
//!
//! Isochronous transfers only work well if the next transfer is already
//! queued at the real device when the current one finishes; otherwise the
//! device has nothing to transfer in the (micro)frames in between and data is
//! lost. In contrast to the generic [`EndpointWorker`](super::endpoint::EndpointWorker),
//! which processes one TD at a time, this worker reads ahead on the transfer
//! ring and keeps several transfers in flight.
//!
//! Each isochronous TD of the guest becomes one packet of a transfer on the
//! real device. Several TDs are bundled into one transfer.
//!
//! Isochronous errors never halt the endpoint (xHCI spec 4.10.2); a failed TD
//! is reported with an error completion code and the endpoint carries on.

use std::collections::VecDeque;

use anyhow::anyhow;
use tokio::{runtime, select, sync::mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, trace, warn};

use crate::{
    device::{
        bus::BusDeviceRef,
        pci::constants::xhci::device_slots::endpoint_state,
        xhci::{
            endpoint::{EndpointMessage, EndpointSender},
            interrupter::EventSender,
            linked_ring::LinkedRing,
            real_endpoint_handle::{
                IsochPacketRequest, IsochPacketResult, IsochPacketStatus, RealIsochEndpointHandle,
            },
            slot_manager::EndpointContext,
            trb::{CompletionCode, EventTrb, TransferTrbVariant},
        },
    },
    oneshot_anyhow::SendWithAnyhowError,
};

/// Maximum number of TDs bundled into one transfer on the real device.
const MAX_TDS_PER_TRANSFER: usize = 32;
/// Maximum number of transfers in flight on the real device.
const MAX_TRANSFERS_IN_FLIGHT: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IsochTrbKind {
    Data {
        data_pointer: u64,
        length: u32,
        interrupt_on_short: bool,
        interrupt_on_completion: bool,
        immediate_data: bool,
    },
    EventData {
        event_data: u64,
        interrupt_on_completion: bool,
    },
    NoOp {
        interrupt_on_completion: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IsochTrbEntry {
    address: u64,
    kind: IsochTrbKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IsochTd {
    /// Ring position (address and cycle state) of the TD's first TRB.
    start: (u64, bool),
    trbs: Vec<IsochTrbEntry>,
}

impl IsochTd {
    fn length(&self) -> usize {
        self.trbs
            .iter()
            .map(|trb| match trb.kind {
                IsochTrbKind::Data { length, .. } => length as usize,
                _ => 0,
            })
            .sum()
    }

    fn has_data(&self) -> bool {
        self.trbs
            .iter()
            .any(|trb| matches!(trb.kind, IsochTrbKind::Data { .. }))
    }

    /// Where errors are reported: the last TRB that transfers data.
    fn error_trb(&self) -> (u64, u32) {
        self.trbs
            .iter()
            .rev()
            .find_map(|trb| match trb.kind {
                IsochTrbKind::Data { length, .. } => Some((trb.address, length)),
                _ => None,
            })
            .unwrap_or((self.trbs[self.trbs.len() - 1].address, 0))
    }
}

#[derive(Debug)]
enum InFlight {
    /// TDs submitted as one transfer to the real device.
    Transfer(Vec<IsochTd>),
    /// A TD without data that completes as soon as it reaches the front.
    Local(IsochTd),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Stopped,
}

enum Wake {
    Message(Option<EndpointMessage>),
    Completion(anyhow::Result<Vec<IsochPacketResult>>),
    Detached,
}

#[derive(Debug)]
pub struct IsochEndpointWorker<R: RealIsochEndpointHandle> {
    slot_id: u8,
    endpoint_id: u8,
    direction_in: bool,
    state: State,
    context: EndpointContext,
    transfer_ring: LinkedRing,
    dma_bus: BusDeviceRef,
    event_sender: EventSender,
    recv: mpsc::UnboundedReceiver<EndpointMessage>,
    /// None once the device was detached.
    real_endpoint: Option<R>,
    detach: CancellationToken,
    /// TRBs of a TD whose last TRB is not on the ring yet.
    collecting: Option<IsochTd>,
    in_flight: VecDeque<InFlight>,
}

impl<R: RealIsochEndpointHandle> IsochEndpointWorker<R> {
    #[allow(clippy::too_many_arguments)]
    pub fn launch(
        async_runtime: &runtime::Handle,
        dma_bus: BusDeviceRef,
        event_sender: EventSender,
        slot_id: u8,
        endpoint_id: u8,
        context: EndpointContext,
        real_endpoint: Option<R>,
        detach: CancellationToken,
    ) -> EndpointSender {
        let (sender, recv) = mpsc::unbounded_channel();

        context.set_state(endpoint_state::RUNNING);
        let (dequeue_pointer, cycle_state) = context.get_dequeue_pointer_and_cycle_state();
        let transfer_ring = LinkedRing::new(dma_bus.clone(), dequeue_pointer, cycle_state);

        let worker = Self {
            slot_id,
            endpoint_id,
            // Odd endpoint ids are IN endpoints.
            direction_in: endpoint_id % 2 == 1,
            state: State::Running,
            context,
            transfer_ring,
            dma_bus,
            event_sender,
            recv,
            real_endpoint,
            detach,
            collecting: None,
            in_flight: VecDeque::new(),
        };
        async_runtime.spawn(worker.run());

        EndpointSender::new(sender)
    }

    async fn run(self) {
        if let Err(err) = self.run_loop().await {
            warn!("isochronous endpoint stopped unexpectedly: {err}");
        }
    }

    async fn run_loop(mut self) -> anyhow::Result<()> {
        loop {
            if self.state == State::Running {
                self.fill()?;
            }

            match self.wait().await {
                Wake::Completion(result) => {
                    let results = result?;
                    let Some(InFlight::Transfer(tds)) = self.in_flight.pop_front() else {
                        return Err(anyhow!("completion without transfer at the queue front"));
                    };
                    if results
                        .iter()
                        .any(|r| r.status == IsochPacketStatus::Disconnect)
                    {
                        // Let the other endpoints and the port know.
                        self.detach.cancel();
                    }
                    self.complete_transfer(&tds, &results)?;
                }
                Wake::Detached => self.handle_detach()?,
                Wake::Message(msg) => {
                    let msg = msg.ok_or_else(|| anyhow!("endpoint channel closed"))?;
                    trace!("isochronous endpoint received: {msg:?}");
                    match (self.state, msg) {
                        (State::Running, EndpointMessage::Doorbell) => {}
                        (State::Running, EndpointMessage::Stop(completion)) => {
                            self.stop().await?;
                            completion.send_anyhow(CompletionCode::Success)?;
                        }
                        (State::Stopped, EndpointMessage::Doorbell) => {
                            self.context.set_state(endpoint_state::RUNNING);
                            self.state = State::Running;
                        }
                        (
                            State::Stopped,
                            EndpointMessage::SetTrDequeuePointer(pointer, cycle_state, completion),
                        ) => {
                            self.transfer_ring.set_dequeue_pointer(pointer, cycle_state);
                            self.context
                                .set_dequeue_pointer_and_cycle_state(pointer, cycle_state);
                            completion.send_anyhow(CompletionCode::Success)?;
                        }
                        (_, EndpointMessage::Terminate(sender)) => {
                            if self.state == State::Running {
                                self.stop().await?;
                            }
                            self.context.set_state(endpoint_state::DISABLED);
                            sender.send_anyhow(())?;
                            return Ok(());
                        }
                        (state, msg) => {
                            warn!("invalid endpoint action: {msg:?} in state {state:?}");
                            if let EndpointMessage::Stop(sender)
                            | EndpointMessage::Reset(sender)
                            | EndpointMessage::SetTrDequeuePointer(_, _, sender) = msg
                            {
                                sender.send_anyhow(CompletionCode::ContextStateError)?;
                            }
                        }
                    }
                }
            }
        }
    }

    async fn wait(&mut self) -> Wake {
        let completions_enabled = self.state == State::Running
            && matches!(self.in_flight.front(), Some(InFlight::Transfer(_)));
        let detach_enabled = self.real_endpoint.is_some();
        let real_endpoint = self.real_endpoint.as_mut();

        select! {
            biased;
            // The future is only polled if the branch is enabled, which
            // implies that the real endpoint exists.
            result = async move {
                real_endpoint.expect("real endpoint exists").next_completion().await
            }, if completions_enabled && detach_enabled => Wake::Completion(result),
            msg = self.recv.recv() => Wake::Message(msg),
            () = self.detach.cancelled(), if detach_enabled => Wake::Detached,
        }
    }

    // ---------------------------------------------------------------------
    // Reading TDs from the ring
    // ---------------------------------------------------------------------

    /// Read TRBs until a TD is complete. Returns the address of an
    /// unsupported TRB as error.
    fn next_td(&mut self) -> Option<Result<IsochTd, u64>> {
        while let Some(trb) = self.transfer_ring.next_trb() {
            let position = self.transfer_ring.get_dequeue_pointer();
            self.transfer_ring.advance();

            let (kind, chain) = match TransferTrbVariant::parse(trb.buffer) {
                TransferTrbVariant::Isoch(isoch) => (
                    IsochTrbKind::Data {
                        data_pointer: isoch.data_pointer,
                        length: isoch.transfer_length,
                        interrupt_on_short: isoch.interrupt_on_short,
                        interrupt_on_completion: isoch.interrupt_on_completion,
                        immediate_data: isoch.immediate_data,
                    },
                    isoch.chain,
                ),
                TransferTrbVariant::Normal(normal) => (
                    IsochTrbKind::Data {
                        data_pointer: normal.data_pointer,
                        length: normal.transfer_length,
                        interrupt_on_short: normal.interrupt_on_short,
                        interrupt_on_completion: normal.interrupt_on_completion,
                        immediate_data: normal.immediate_data,
                    },
                    normal.chain,
                ),
                TransferTrbVariant::EventData(event_data) => (
                    IsochTrbKind::EventData {
                        event_data: event_data.event_data,
                        interrupt_on_completion: event_data.interrupt_on_completion,
                    },
                    event_data.chain,
                ),
                TransferTrbVariant::NoOp(noop) => (
                    IsochTrbKind::NoOp {
                        interrupt_on_completion: noop.interrupt_on_completion,
                    },
                    noop.chain,
                ),
                variant => {
                    warn!(
                        "Unsupported TRB on isochronous endpoint (slot {}, ep {}): {variant:?}",
                        self.slot_id, self.endpoint_id
                    );
                    self.collecting = None;
                    return Some(Err(trb.address));
                }
            };

            let td = self.collecting.get_or_insert_with(|| IsochTd {
                start: position,
                trbs: vec![],
            });
            td.trbs.push(IsochTrbEntry {
                address: trb.address,
                kind,
            });
            if !chain {
                return self.collecting.take().map(Ok);
            }
        }

        None
    }

    /// Move TDs from the ring to the real device until enough transfers are
    /// in flight or the ring is empty.
    fn fill(&mut self) -> anyhow::Result<()> {
        loop {
            self.complete_local_tds()?;

            let transfers_in_flight = self
                .real_endpoint
                .as_ref()
                .map_or(0, RealIsochEndpointHandle::in_flight);
            if transfers_in_flight >= MAX_TRANSFERS_IN_FLIGHT {
                return Ok(());
            }

            let mut tds = vec![];
            let mut local_td = None;
            while tds.len() < MAX_TDS_PER_TRANSFER {
                match self.next_td() {
                    None => break,
                    Some(Err(address)) => {
                        self.send_event(address, 0, CompletionCode::TrbError, false)?;
                    }
                    Some(Ok(td)) if !td.has_data() => {
                        // Keep the TD order: finish this transfer, the local
                        // TD completes after it.
                        local_td = Some(td);
                        break;
                    }
                    Some(Ok(td)) => tds.push(td),
                }
            }

            if tds.is_empty() && local_td.is_none() {
                return Ok(());
            }

            if !tds.is_empty() {
                if self.real_endpoint.is_some() {
                    let packets = tds.iter().map(|td| self.packet_request(td)).collect();
                    trace!("submitting isochronous transfer with {} TDs", tds.len());
                    if let Some(real_endpoint) = self.real_endpoint.as_mut() {
                        real_endpoint.submit(packets);
                    }
                    self.in_flight.push_back(InFlight::Transfer(tds));
                } else {
                    // Device is gone.
                    for td in &tds {
                        self.complete_td_with_error(td)?;
                    }
                }
            }
            if let Some(td) = local_td {
                self.in_flight.push_back(InFlight::Local(td));
            }
        }
    }

    fn packet_request(&self, td: &IsochTd) -> IsochPacketRequest {
        let length = td.length();
        if self.direction_in {
            return IsochPacketRequest {
                length,
                data: vec![],
            };
        }

        let mut data = Vec::with_capacity(length);
        for trb in &td.trbs {
            if let IsochTrbKind::Data {
                data_pointer,
                length,
                immediate_data,
                ..
            } = trb.kind
            {
                let length = length as usize;
                if immediate_data {
                    let bytes = data_pointer.to_le_bytes();
                    data.extend_from_slice(&bytes[..length.min(bytes.len())]);
                } else {
                    let start = data.len();
                    data.resize(start + length, 0);
                    self.dma_bus.read_bulk(data_pointer, &mut data[start..]);
                }
            }
        }

        IsochPacketRequest {
            length: data.len(),
            data,
        }
    }

    // ---------------------------------------------------------------------
    // Completing TDs
    // ---------------------------------------------------------------------

    fn send_event(
        &self,
        address: u64,
        residual: u32,
        completion_code: CompletionCode,
        event_data: bool,
    ) -> anyhow::Result<()> {
        self.event_sender.send(EventTrb::new_transfer_event_trb(
            address,
            residual,
            completion_code,
            event_data,
            self.endpoint_id,
            self.slot_id,
        ))
    }

    fn complete_local_tds(&mut self) -> anyhow::Result<()> {
        while let Some(InFlight::Local(_)) = self.in_flight.front() {
            let Some(InFlight::Local(td)) = self.in_flight.pop_front() else {
                unreachable!("checked front");
            };
            self.complete_td(&td, &[])?;
        }
        Ok(())
    }

    fn complete_transfer(
        &mut self,
        tds: &[IsochTd],
        results: &[IsochPacketResult],
    ) -> anyhow::Result<()> {
        for (i, td) in tds.iter().enumerate() {
            match results.get(i) {
                Some(result) if result.status == IsochPacketStatus::Success => {
                    self.complete_td(td, &result.data)?;
                }
                Some(result) => {
                    debug!(
                        "isochronous packet failed on slot {} ep {}: {:?}",
                        self.slot_id, self.endpoint_id, result.status
                    );
                    self.complete_td_with_error(td)?;
                }
                None => {
                    warn!("missing result for isochronous packet");
                    self.complete_td_with_error(td)?;
                }
            }
        }
        self.complete_local_tds()
    }

    /// Report a failed TD. A single event is generated, on the TD's last TRB
    /// with data, which is what drivers expect.
    fn complete_td_with_error(&self, td: &IsochTd) -> anyhow::Result<()> {
        let (address, residual) = td.error_trb();
        self.send_event(
            address,
            residual,
            CompletionCode::UsbTransactionError,
            false,
        )
    }

    /// Complete a successfully transferred TD. For IN endpoints, `data`
    /// contains the received bytes, which are distributed over the TD's TRBs.
    ///
    /// At most one event is generated for a short TD: on the TRB where the
    /// data ended if it has ISP or IOC set, otherwise on the next TRB with
    /// IOC set.
    fn complete_td(&self, td: &IsochTd, data: &[u8]) -> anyhow::Result<()> {
        let mut remaining_data = data;
        let mut short_residual: Option<u32> = None;
        let mut short_reported = false;
        let mut edtla: u32 = 0;

        for trb in &td.trbs {
            match trb.kind {
                IsochTrbKind::Data {
                    data_pointer,
                    length,
                    interrupt_on_short,
                    interrupt_on_completion,
                    ..
                } => match short_residual {
                    None => {
                        let transferred = if self.direction_in {
                            let count = (length as usize).min(remaining_data.len());
                            self.dma_bus
                                .write_bulk(data_pointer, &remaining_data[..count]);
                            remaining_data = &remaining_data[count..];
                            count as u32
                        } else {
                            length
                        };
                        edtla = edtla.wrapping_add(transferred);

                        if transferred < length {
                            let residual = length - transferred;
                            short_residual = Some(residual);
                            if interrupt_on_short || interrupt_on_completion {
                                self.send_event(
                                    trb.address,
                                    residual,
                                    CompletionCode::ShortPacket,
                                    false,
                                )?;
                                short_reported = true;
                            }
                        } else if interrupt_on_completion {
                            self.send_event(trb.address, 0, CompletionCode::Success, false)?;
                        }
                    }
                    Some(residual) => {
                        if interrupt_on_completion && !short_reported {
                            self.send_event(
                                trb.address,
                                residual,
                                CompletionCode::ShortPacket,
                                false,
                            )?;
                            short_reported = true;
                        }
                    }
                },
                IsochTrbKind::EventData {
                    event_data,
                    interrupt_on_completion,
                } => {
                    if interrupt_on_completion {
                        let code = if short_residual.is_some() {
                            CompletionCode::ShortPacket
                        } else {
                            CompletionCode::Success
                        };
                        self.send_event(event_data, edtla, code, true)?;
                    }
                    edtla = 0;
                }
                IsochTrbKind::NoOp {
                    interrupt_on_completion,
                } => {
                    if interrupt_on_completion {
                        self.send_event(trb.address, 0, CompletionCode::Success, false)?;
                    }
                }
            }
        }

        if !remaining_data.is_empty() {
            warn!(
                "isochronous IN packet larger than TD ({} bytes left over)",
                remaining_data.len()
            );
        }

        Ok(())
    }

    // ---------------------------------------------------------------------
    // Stop and detach
    // ---------------------------------------------------------------------

    /// Cancel all transfers and rewind the ring to the first TD that was not
    /// transferred.
    async fn stop(&mut self) -> anyhow::Result<()> {
        if let Some(real_endpoint) = self.real_endpoint.as_mut() {
            real_endpoint.cancel_all();
        }

        let mut restart: Option<(u64, bool)> = None;
        while let Some(entry) = self.in_flight.pop_front() {
            match entry {
                InFlight::Local(td) => {
                    if restart.is_none() {
                        self.complete_td(&td, &[])?;
                    }
                }
                InFlight::Transfer(tds) => {
                    let results = match self.real_endpoint.as_mut() {
                        Some(real_endpoint) => real_endpoint.next_completion().await?,
                        None => vec![],
                    };
                    for (i, td) in tds.iter().enumerate() {
                        match (restart, results.get(i)) {
                            (None, Some(result))
                                if result.status != IsochPacketStatus::Cancelled =>
                            {
                                self.complete_transfer(
                                    std::slice::from_ref(td),
                                    std::slice::from_ref(result),
                                )?;
                            }
                            (None, _) => restart = Some(td.start),
                            (Some(_), _) => {}
                        }
                    }
                }
            }
        }

        let collecting = self.collecting.take().map(|td| td.start);
        let (pointer, cycle_state) = restart
            .or(collecting)
            .unwrap_or_else(|| self.transfer_ring.get_dequeue_pointer());
        debug!(
            "stopped isochronous endpoint (slot {}, ep {}) at {pointer:#x}",
            self.slot_id, self.endpoint_id
        );
        self.transfer_ring.set_dequeue_pointer(pointer, cycle_state);
        self.context.set_state(endpoint_state::STOPPED);
        self.context
            .set_dequeue_pointer_and_cycle_state(pointer, cycle_state);
        self.state = State::Stopped;

        Ok(())
    }

    /// The device is gone: release it and fail everything that is in flight.
    fn handle_detach(&mut self) -> anyhow::Result<()> {
        debug!(
            "device detached, failing isochronous transfers (slot {}, ep {})",
            self.slot_id, self.endpoint_id
        );
        self.real_endpoint = None;
        while let Some(entry) = self.in_flight.pop_front() {
            match entry {
                InFlight::Transfer(tds) => {
                    for td in &tds {
                        self.complete_td_with_error(td)?;
                    }
                }
                InFlight::Local(td) => self.complete_td(&td, &[])?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub mod testutils {
        use std::{future::Future, pin::Pin};

        use super::*;

        /// Completes every packet immediately. IN packets are filled with
        /// `DATA_BYTE` and are `short_by` bytes shorter than requested.
        #[derive(Debug, Default)]
        pub struct MockRealIsochEndpoint {
            pub submitted: Vec<Vec<IsochPacketRequest>>,
            pub pending: VecDeque<Vec<IsochPacketRequest>>,
            pub short_by: usize,
            pub cancelled: bool,
        }

        pub const DATA_BYTE: u8 = 0xab;

        impl RealIsochEndpointHandle for MockRealIsochEndpoint {
            type CompletionFuture<'a> =
                Pin<Box<dyn Future<Output = anyhow::Result<Vec<IsochPacketResult>>> + Send + 'a>>;

            fn submit(&mut self, packets: Vec<IsochPacketRequest>) {
                self.submitted.push(packets.clone());
                self.pending.push_back(packets);
            }

            fn next_completion(&mut self) -> Self::CompletionFuture<'_> {
                Box::pin(async {
                    let packets = self
                        .pending
                        .pop_front()
                        .ok_or_else(|| anyhow!("no transfer pending"))?;
                    Ok(packets
                        .iter()
                        .map(|packet| {
                            if self.cancelled {
                                return IsochPacketResult {
                                    status: IsochPacketStatus::Cancelled,
                                    actual_length: 0,
                                    data: vec![],
                                };
                            }
                            let in_data = packet.data.is_empty();
                            let actual_length = if in_data {
                                packet.length.saturating_sub(self.short_by)
                            } else {
                                packet.length
                            };
                            IsochPacketResult {
                                status: IsochPacketStatus::Success,
                                actual_length,
                                data: if in_data {
                                    vec![DATA_BYTE; actual_length]
                                } else {
                                    vec![]
                                },
                            }
                        })
                        .collect())
                })
            }

            fn in_flight(&self) -> usize {
                self.pending.len()
            }

            fn cancel_all(&mut self) {
                self.cancelled = true;
            }
        }
    }

    use std::sync::Arc;

    use testutils::{MockRealIsochEndpoint, DATA_BYTE};

    use crate::{
        device::{
            bus::{testutils::TestBusDevice, BusDevice},
            xhci::{interrupter::tests::testutils::MockInterrupter, trb::EventTrb},
        },
        dynamic_bus::DynamicBus,
    };

    const SLOT_ID: u8 = 1;
    const CONTEXT: u64 = 0x0;
    const RING: u64 = 0x100;
    const BUFFERS: u64 = 0x1000;

    const ISP: u8 = 0x04;
    const CHAIN: u8 = 0x10;
    const IOC: u8 = 0x20;
    const IDT: u8 = 0x40;
    const TYPE_NORMAL: u8 = 1;
    const TYPE_ISOCH: u8 = 5;

    struct Setup {
        dma_bus: Arc<DynamicBus>,
        interrupter: MockInterrupter,
        worker: IsochEndpointWorker<MockRealIsochEndpoint>,
        next_trb: u64,
    }

    impl Setup {
        fn new(endpoint_id: u8) -> Self {
            let dma_bus = Arc::new(DynamicBus::new());
            dma_bus
                .add(0x0, Arc::new(TestBusDevice::new(&[0; 0x4000])))
                .unwrap();
            let context = EndpointContext::new(CONTEXT, dma_bus.clone());
            context.set_dequeue_pointer_and_cycle_state(RING, true);
            let (event_sender, interrupter) = MockInterrupter::new();
            let (_sender, recv) = mpsc::unbounded_channel();

            let worker = IsochEndpointWorker {
                slot_id: SLOT_ID,
                endpoint_id,
                direction_in: endpoint_id % 2 == 1,
                state: State::Running,
                context,
                transfer_ring: LinkedRing::new(dma_bus.clone(), RING, true),
                dma_bus: dma_bus.clone(),
                event_sender,
                recv,
                real_endpoint: Some(MockRealIsochEndpoint::default()),
                detach: CancellationToken::new(),
                collecting: None,
                in_flight: VecDeque::new(),
            };

            Self {
                dma_bus,
                interrupter,
                worker,
                next_trb: RING,
            }
        }

        /// Append a TRB with the cycle bit set to the ring; returns its address.
        fn push_trb(&mut self, trb_type: u8, data_pointer: u64, length: u32, flags: u8) -> u64 {
            let mut trb = [0u8; 16];
            trb[0..8].copy_from_slice(&data_pointer.to_le_bytes());
            trb[8..12].copy_from_slice(&length.to_le_bytes());
            trb[12] = flags | 0x1;
            trb[13] = trb_type << 2;
            let address = self.next_trb;
            self.dma_bus.write_bulk(address, &trb);
            self.next_trb += 16;
            address
        }

        fn read(&self, address: u64, length: usize) -> Vec<u8> {
            let mut data = vec![0; length];
            self.dma_bus.read_bulk(address, &mut data);
            data
        }

        fn real(&mut self) -> &mut MockRealIsochEndpoint {
            self.worker.real_endpoint.as_mut().unwrap()
        }

        async fn complete_one(&mut self) {
            let results = self.real().next_completion().await.unwrap();
            let Some(InFlight::Transfer(tds)) = self.worker.in_flight.pop_front() else {
                panic!("no transfer in flight");
            };
            self.worker.complete_transfer(&tds, &results).unwrap();
        }

        async fn event(&mut self) -> EventTrb {
            self.interrupter.await_event().await.unwrap()
        }

        fn transfer_event(&self, address: u64, residual: u32, code: CompletionCode) -> EventTrb {
            EventTrb::new_transfer_event_trb(
                address,
                residual,
                code,
                false,
                self.worker.endpoint_id,
                SLOT_ID,
            )
        }
    }

    #[tokio::test]
    async fn in_tds_are_bundled_and_filled() {
        let mut setup = Setup::new(3);
        let first = setup.push_trb(TYPE_ISOCH, BUFFERS, 100, ISP | IOC);
        let second = setup.push_trb(TYPE_ISOCH, BUFFERS + 0x100, 200, ISP | IOC);

        setup.worker.fill().unwrap();
        let submitted = &setup.real().submitted;
        assert_eq!(submitted.len(), 1);
        assert_eq!(
            submitted[0].iter().map(|p| p.length).collect::<Vec<_>>(),
            vec![100, 200]
        );

        setup.complete_one().await;
        assert_eq!(
            setup.event().await,
            setup.transfer_event(first, 0, CompletionCode::Success)
        );
        assert_eq!(
            setup.event().await,
            setup.transfer_event(second, 0, CompletionCode::Success)
        );
        assert_eq!(setup.read(BUFFERS, 100), vec![DATA_BYTE; 100]);
        assert_eq!(setup.read(BUFFERS + 0x100, 200), vec![DATA_BYTE; 200]);
        assert_eq!(setup.read(BUFFERS + 0x100 + 200, 1), vec![0]);
        assert!(setup.interrupter.is_empty());
    }

    #[tokio::test]
    async fn short_in_td_reports_once() {
        let mut setup = Setup::new(3);
        setup.real().short_by = 30;
        // TD of two TRBs; the data ends in the first one.
        let first = setup.push_trb(TYPE_ISOCH, BUFFERS, 50, ISP | CHAIN);
        setup.push_trb(TYPE_NORMAL, BUFFERS + 0x100, 20, ISP | IOC);

        setup.worker.fill().unwrap();
        setup.complete_one().await;

        // 70 bytes requested, 40 received: 10 missing in the first TRB.
        assert_eq!(
            setup.event().await,
            setup.transfer_event(first, 10, CompletionCode::ShortPacket)
        );
        assert!(setup.interrupter.is_empty());
        assert_eq!(
            setup.read(BUFFERS, 41),
            [vec![DATA_BYTE; 40], vec![0]].concat()
        );
        assert_eq!(setup.read(BUFFERS + 0x100, 1), vec![0]);
    }

    #[tokio::test]
    async fn out_td_gathers_data() {
        let mut setup = Setup::new(2);
        setup.dma_bus.write_bulk(BUFFERS, &[1, 2, 3, 4]);
        setup.dma_bus.write_bulk(BUFFERS + 0x100, &[5, 6]);
        setup.push_trb(TYPE_ISOCH, BUFFERS, 4, CHAIN);
        setup.push_trb(TYPE_NORMAL, BUFFERS + 0x100, 2, CHAIN);
        let last = setup.push_trb(
            TYPE_NORMAL,
            u64::from_le_bytes([7, 8, 0, 0, 0, 0, 0, 0]),
            2,
            IDT | IOC,
        );

        setup.worker.fill().unwrap();
        assert_eq!(
            setup.real().submitted[0][0].data,
            vec![1, 2, 3, 4, 5, 6, 7, 8]
        );

        setup.complete_one().await;
        assert_eq!(
            setup.event().await,
            setup.transfer_event(last, 0, CompletionCode::Success)
        );
        assert!(setup.interrupter.is_empty());
    }

    #[tokio::test]
    async fn incomplete_td_waits_for_last_trb() {
        let mut setup = Setup::new(3);
        setup.push_trb(TYPE_ISOCH, BUFFERS, 50, CHAIN);

        setup.worker.fill().unwrap();
        assert!(setup.real().submitted.is_empty());

        setup.push_trb(TYPE_NORMAL, BUFFERS + 0x100, 50, IOC);
        setup.worker.fill().unwrap();
        assert_eq!(setup.real().submitted[0][0].length, 100);
    }

    #[tokio::test]
    async fn transfers_are_limited_and_bundled() {
        let mut setup = Setup::new(3);
        let tds = MAX_TDS_PER_TRANSFER * (MAX_TRANSFERS_IN_FLIGHT + 1);
        for i in 0..tds {
            setup.push_trb(TYPE_ISOCH, BUFFERS + i as u64 * 8, 8, IOC);
        }

        setup.worker.fill().unwrap();
        assert_eq!(setup.real().submitted.len(), MAX_TRANSFERS_IN_FLIGHT);
        assert!(setup
            .real()
            .submitted
            .iter()
            .all(|transfer| transfer.len() == MAX_TDS_PER_TRANSFER));

        // Completing one transfer makes room for the rest.
        setup.complete_one().await;
        setup.worker.fill().unwrap();
        assert_eq!(setup.real().submitted.len(), MAX_TRANSFERS_IN_FLIGHT + 1);
    }

    #[tokio::test]
    async fn stop_rewinds_to_first_untransferred_td() {
        let mut setup = Setup::new(3);
        let first = setup.push_trb(TYPE_ISOCH, BUFFERS, 8, IOC);
        setup.push_trb(TYPE_ISOCH, BUFFERS + 8, 8, IOC);
        // incomplete TD at the end
        setup.push_trb(TYPE_ISOCH, BUFFERS + 16, 8, CHAIN);

        setup.worker.fill().unwrap();
        setup.worker.stop().await.unwrap();

        assert_eq!(setup.worker.state, State::Stopped);
        assert_eq!(
            setup.worker.context.get_dequeue_pointer_and_cycle_state(),
            (first, true)
        );
        assert_eq!(
            setup.worker.transfer_ring.get_dequeue_pointer(),
            (first, true)
        );
        assert_eq!(setup.read(CONTEXT, 1)[0] & 0x7, endpoint_state::STOPPED);
        assert!(setup.interrupter.is_empty());
    }

    #[tokio::test]
    async fn detach_fails_tds() {
        let mut setup = Setup::new(3);
        let first = setup.push_trb(TYPE_ISOCH, BUFFERS, 8, IOC);
        setup.worker.fill().unwrap();

        setup.worker.handle_detach().unwrap();
        assert_eq!(
            setup.event().await,
            setup.transfer_event(first, 8, CompletionCode::UsbTransactionError)
        );

        // Without device, TDs fail immediately.
        let second = setup.push_trb(TYPE_ISOCH, BUFFERS, 8, IOC);
        setup.worker.fill().unwrap();
        assert_eq!(
            setup.event().await,
            setup.transfer_event(second, 8, CompletionCode::UsbTransactionError)
        );
    }
}
