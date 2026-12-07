use std::{fmt::Debug, future::Future};

use crate::device::xhci::{hotplug_endpoint_handle::BaseEndpointHandle, usbrequest::UsbRequest};

pub trait RealControlEndpointHandle: BaseEndpointHandle {
    type TrbCompletionFuture<'a>: Future<Output = anyhow::Result<ControlRequestProcessingResult>>
        + Send
        + 'a;

    fn submit_control_request(&mut self, request: UsbRequest) -> anyhow::Result<()>;
    fn next_completion(&mut self) -> Self::TrbCompletionFuture<'_>;
}

#[derive(Debug, Clone)]
pub enum ControlRequestProcessingResult {
    Disconnect,
    Stall,
    TransactionError,
    SuccessfulControlIn(Vec<u8>),
    SuccessfulControlOut,
}

pub trait RealOutEndpointHandle: BaseEndpointHandle {
    type TrbCompletionFuture<'a>: Future<Output = anyhow::Result<OutTrbProcessingResult>>
        + Send
        + 'a;

    fn submit(&mut self, data: Vec<u8>) -> anyhow::Result<()>;
    fn next_completion(&mut self) -> Self::TrbCompletionFuture<'_>;
}

#[derive(Debug)]
pub enum OutTrbProcessingStatus {
    Disconnect,
    Stall,
    TransactionError,
    Success,
}

#[derive(Debug)]
pub struct OutTrbProcessingResult {
    pub status: OutTrbProcessingStatus,
    pub length: usize,
}

pub trait RealInEndpointHandle: BaseEndpointHandle {
    type TrbCompletionFuture<'a>: Future<Output = anyhow::Result<InTrbProcessingResult>> + Send + 'a;

    fn submit(&mut self, data: usize) -> anyhow::Result<()>;
    fn next_completion(&mut self) -> Self::TrbCompletionFuture<'_>;
}

#[derive(Debug)]
pub enum InTrbProcessingStatus {
    Disconnect,
    Stall,
    TransactionError,
    Success,
}

#[derive(Debug)]
pub struct InTrbProcessingResult {
    pub status: InTrbProcessingStatus,
    pub data: Vec<u8>,
}

/// One packet (one isochronous TD of the guest) of an isochronous transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsochPacketRequest {
    /// Number of bytes to transfer. For OUT endpoints, equal to `data.len()`.
    pub length: usize,
    /// The data to send; empty for IN endpoints.
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsochPacketStatus {
    Success,
    /// The transfer was cancelled before the packet was transferred.
    Cancelled,
    Disconnect,
    TransactionError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsochPacketResult {
    pub status: IsochPacketStatus,
    /// Number of bytes transferred.
    pub actual_length: usize,
    /// The received data (`actual_length` bytes); empty for OUT endpoints.
    pub data: Vec<u8>,
}

/// An isochronous endpoint of a real device.
///
/// Unlike the other endpoint handles, multiple transfers can be in flight.
/// Each transfer bundles several packets. Completions are delivered in
/// submission order, with one result per submitted packet.
pub trait RealIsochEndpointHandle: Debug + Send + 'static {
    type CompletionFuture<'a>: Future<Output = anyhow::Result<Vec<IsochPacketResult>>> + Send + 'a;

    fn submit(&mut self, packets: Vec<IsochPacketRequest>);
    /// Wait for the oldest submitted transfer. Must be cancel-safe.
    fn next_completion(&mut self) -> Self::CompletionFuture<'_>;
    /// Number of submitted transfers that were not returned by `next_completion` yet.
    fn in_flight(&self) -> usize;
    /// Request cancellation of all submitted transfers. Their completions are
    /// still delivered by `next_completion`.
    fn cancel_all(&mut self);
}
