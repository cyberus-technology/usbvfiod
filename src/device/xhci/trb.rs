//! Abstraction of the Transfer Request Block (TRB) of a USB3 Host (XHCI) controller.
//!
//! See XHCI specification Section 3.2.7 for an overview on TRB.

use thiserror::Error;
use tracing::warn;

use super::super::pci::constants::xhci::rings::trb_types::{self, *};

/// Dedicated type to indicate that a 16 byte array represents the contents
/// of a Transfer Request Block.
pub type RawTrbBuffer = [u8; 16];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTrb {
    pub address: u64,
    pub buffer: RawTrbBuffer,
}

/// Create a zero-initiliated TRB buffer.
pub const fn zeroed_trb_buffer() -> RawTrbBuffer {
    [0; 16]
}

/// Represents a TRB that the XHCI controller can place on the event ring.
///
/// See XHCI specification Section 6.4.2 for detailed event TRB type descriptions.
#[derive(Debug, PartialEq, Eq)]
pub enum EventTrb {
    Transfer(TransferEventTrbData),
    CommandCompletion(CommandCompletionEventTrbData),
    PortStatusChange(PortStatusChangeEventTrbData),
    //BandwidthRequest,
    //Doorbell,
    //HostController,
    //DeviceNotification,
    //MfIndexWrap,
}

impl EventTrb {
    /// Generates the byte representation of the TRB.
    ///
    /// The cycle bit's value does not depend on the TRB but on the ring that
    /// the TRB will be placed on.
    ///
    /// # Parameters
    ///
    /// - `cycle_bit`: value to set the cycle bit to. Has to match the ring
    ///   where the caller will write the TRB on.
    pub fn to_bytes(&self, cycle_bit: bool) -> RawTrbBuffer {
        // layout the event-type-specific data
        let mut trb_data = match self {
            Self::Transfer(data) => data.to_bytes(),
            Self::CommandCompletion(data) => data.to_bytes(),
            Self::PortStatusChange(data) => data.to_bytes(),
        };
        // set cycle bit
        trb_data[12] = (trb_data[12] & !0x1) | cycle_bit as u8;

        trb_data
    }
}

/// Stores the relevant data for a Command Completion Event.
///
/// Do not use this struct directly, use EventTrb::new_command_completion_event_trb
/// instead.
#[derive(Debug, PartialEq, Eq)]
pub struct CommandCompletionEventTrbData {
    command_trb_pointer: u64,
    command_completion_parameter: u32,
    completion_code: CompletionCode,
    slot_id: u8,
}

impl EventTrb {
    /// Create a new Command Completion Event TRB.
    ///
    /// The XHCI spec describes this structure in Section 6.4.2.2.
    ///
    /// # Parameters
    ///
    /// - `command_trb_pointer`: 64-bit address of the Command TRB that
    ///   generated this event. The address has to be 16-byte-aligned, so the
    ///   lowest four bit have to be 0.
    /// - `command_completion_parameter`: Depends on the associated command.
    ///   This is a 24-bit value, so the highest eight bit are ignored.
    /// - `completion_code`: Encodes the completion status of the associated
    ///   command.
    /// - `slot_id`: The slot associated with command that generated this
    ///   event.
    pub fn new_command_completion_event_trb(
        command_trb_pointer: u64,
        command_completion_parameter: u32,
        completion_code: CompletionCode,
        slot_id: u8,
    ) -> Self {
        assert_eq!(
            0,
            command_trb_pointer & 0x0f,
            "command_trb_pointer has to be 16-byte-aligned."
        );
        assert_eq!(
            0,
            command_completion_parameter & 0xff000000,
            "command_completion_parameter has to be a 24-bit value."
        );
        Self::CommandCompletion(CommandCompletionEventTrbData {
            command_trb_pointer,
            command_completion_parameter,
            completion_code,
            slot_id,
        })
    }
}

impl CommandCompletionEventTrbData {
    fn to_bytes(&self) -> RawTrbBuffer {
        let mut trb = zeroed_trb_buffer();

        trb[0..8].copy_from_slice(&self.command_trb_pointer.to_le_bytes());
        trb[8..11].copy_from_slice(&self.command_completion_parameter.to_le_bytes()[0..3]);
        trb[11] = self.completion_code.into();
        trb[13] = COMMAND_COMPLETION_EVENT << 2;
        trb[15] = self.slot_id;

        trb
    }

    #[cfg(test)]
    pub const fn get_completion_code(&self) -> CompletionCode {
        self.completion_code
    }
}

/// Stores the relevant data for a Port Status Change Event.
///
/// Do not use this struct directly, use EventTrb::new_port_status_change_event_trb
/// instead.
#[derive(Debug, PartialEq, Eq)]
pub struct PortStatusChangeEventTrbData {
    port_id: u8,
}

impl EventTrb {
    /// Create a new Port Status Change Event TRB.
    ///
    /// The XHCI spec describes this structure in Section 6.4.2.3.
    ///
    /// # Parameters
    ///
    /// - `port_id`: The number of the root hub port that generated this
    ///   event.
    pub const fn new_port_status_change_event_trb(port_id: u8) -> Self {
        Self::PortStatusChange(PortStatusChangeEventTrbData { port_id })
    }
}

impl PortStatusChangeEventTrbData {
    fn to_bytes(&self) -> RawTrbBuffer {
        let mut bytes = zeroed_trb_buffer();

        bytes[3] = self.port_id;
        bytes[11] = CompletionCode::Success.into();
        bytes[13] = PORT_STATUS_CHANGE_EVENT << 2;

        bytes
    }
}

/// Stores the relevant data for a Transfer Event.
#[derive(Debug, PartialEq, Eq)]
pub struct TransferEventTrbData {
    trb_pointer: u64,
    /// 24 Bit
    trb_transfer_length: u32,
    completion_code: CompletionCode,
    event_data: bool,
    endpoint_id: u8,
    slot_id: u8,
}

impl EventTrb {
    /// Create a new Transfer Event TRB.
    ///
    /// The XHCI spec describes this structure in Section 6.4.2.1.
    ///
    /// # Parameters
    ///
    /// - `trb_pointer`: Pointer to the transfer even that generated the event.
    /// - `trb_transfer_length`: Residual number of bytes not transferred.
    /// - `completion_code`: Encodes the completion status of the associated
    ///   transfer.
    /// - `event_data`: Whether this event was generated by an Event Data TRB.
    /// - `endpoint_id`: On which endpoint the transfer happened.
    /// - `slot_id`: On which slot the transfer happened.
    pub const fn new_transfer_event_trb(
        trb_pointer: u64,
        trb_transfer_length: u32,
        completion_code: CompletionCode,
        event_data: bool,
        endpoint_id: u8,
        slot_id: u8,
    ) -> Self {
        Self::Transfer(TransferEventTrbData {
            trb_pointer,
            trb_transfer_length,
            completion_code,
            event_data,
            endpoint_id,
            slot_id,
        })
    }
}

impl TransferEventTrbData {
    fn to_bytes(&self) -> RawTrbBuffer {
        let mut trb = zeroed_trb_buffer();

        trb[0..8].copy_from_slice(&self.trb_pointer.to_le_bytes());
        trb[8..11].copy_from_slice(&self.trb_transfer_length.to_le_bytes()[0..3]);
        trb[11] = self.completion_code.into();
        trb[12] = (self.event_data as u8) << 2;
        trb[13] = TRANSFER_EVENT << 2;
        trb[14] = self.endpoint_id;
        trb[15] = self.slot_id;

        trb
    }
}

/// Encodes the completion code that some event TRBs contain.
///
/// Refer to Table 6-90 in the XHCI specification for detailed descriptions of each code.
#[repr(u8)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CompletionCode {
    Invalid = 0,
    Success = 1,
    DataBufferError = 2,
    BabbleDetectedError = 3,
    UsbTransactionError = 4,
    TrbError = 5,
    StallError = 6,
    ResourceError = 7,
    BandwidthError = 8,
    NoSlotsAvailableError = 9,
    InvalidStreamTypeError = 10,
    SlotNotEnabledError = 11,
    EndpointNotEnabledError = 12,
    ShortPacket = 13,
    RingUnderrun = 14,
    RingOverrun = 15,
    VfEventRingFullError = 16,
    ParameterError = 17,
    BandwidthOverrunError = 18,
    ContextStateError = 19,
    NoPingResponseError = 20,
    EventRingFullError = 21,
    IncompatibleDeviceError = 22,
    MissedServiceError = 23,
    CommandRingStopped = 24,
    CommandAborted = 25,
    Stopped = 26,
    StoppedLengthInvalid = 27,
    StoppedShortedPacket = 28,
    MaxExitLatencyTooLargeError = 29,
    // Reserved = 30,
    IsochBufferOverrun = 31,
    EventLostError = 32,
    UndefinedError = 33,
    InvalidStreamIdError = 34,
    SecondaryBandwidthError = 35,
    SplitTransactionError = 36,
    // Reserved = 37 to 191
    // Vendor Defined Error = 192 to 223
    // Vendor Defined Info = 224 to 255
}

impl From<CompletionCode> for u8 {
    fn from(value: CompletionCode) -> Self {
        value as Self
    }
}

/// A trait for types offering a higher-level view of raw TRB bytes.
///
/// All types representing data of TRBs should implement this trait to be
/// usable by the `parse` function.
trait TrbData: Sized {
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError>;
}

/// A trait for `CommandTrbVariant` and `TransferTrbVariant` to allow access
/// to their `Unrecognized` enum variant.
///
/// This trait allows the `parse` function to construct a `Unrecognized`
/// variant of both `CommandTrbVariant` and `TransferTrbVariant` by only
/// specifying a type parameter (which can be inferred).
trait TrbVariant: Sized {
    fn unrecognized(trb_bytes: RawTrbBuffer, err: TrbParseError) -> Self;
}

impl TrbVariant for CommandTrbVariant {
    fn unrecognized(trb_bytes: RawTrbBuffer, err: TrbParseError) -> Self {
        Self::Unrecognized(trb_bytes, err)
    }
}

impl TrbVariant for TransferTrbVariant {
    fn unrecognized(trb_bytes: RawTrbBuffer, err: TrbParseError) -> Self {
        Self::Unrecognized(trb_bytes, err)
    }
}

/// Glue function to construct a `CommandTrbVariant` or `TransferTrbVariant`
/// from raw TRB bytes.
///
/// This function makes the code of `CommandTrbVariant::parse` and
/// `TransferTrbVariant` quite a bit simpler.
///
/// # Type Parameters
///
/// The data of a TRB is abstracted by putting all type-specific information
/// into a type-specific struct such as `LinkTrbData`, and summarizing all
/// different TRB types in an enum such as `CommandTrbVariant`.
///
/// - `O`: The summarizing enum such as `CommandTrbVariant` (short for
///   "Outer").
/// - `I`: The TRB-type-specific struct such as `LinkTrbData` (short for
///   "Inner").
/// - `F`: Type of matching variant constructor (`F` due to convention).
///
/// # Parameters
///
/// - `variant_constructor`: The variant to be constructed.
/// - `trb_bytes`: The raw TRB data to use for parsing.
///
/// # Example
///
/// `parse(CommandTrbVariant::Link, trb_bytes)`
///
/// which is equivalent to
///
/// `parse<CommandTrbVariant, LinkTrbData, Fn(LinkTrbData) ->
/// CommandTrbVariant>(CommandTrbVariant::Link, trb_bytes)`
fn parse<O, I, F>(variant_constructor: F, trb_bytes: RawTrbBuffer) -> O
where
    O: TrbVariant,
    I: TrbData,
    F: Fn(I) -> O,
{
    I::parse(trb_bytes).map_or_else(|err| O::unrecognized(trb_bytes, err), variant_constructor)
}

/// Represents a TRB that the driver can place on the command ring.
#[derive(Debug, PartialEq, Eq)]
pub struct CommandTrb {
    /// Guest memory address where the driver placed the TRB.
    pub address: u64,
    /// Information specific to the particular command TRB variant.
    pub variant: CommandTrbVariant,
}

/// Represents a TRB that the driver can place on the command ring.
///
/// See XHCI specification Section 6.4.3 for detailed command TRB type descriptions.
#[derive(Debug, PartialEq, Eq)]
pub enum CommandTrbVariant {
    NoOp,
    EnableSlot,
    DisableSlot(DisableSlotCommandTrbData),
    AddressDevice(AddressDeviceCommandTrbData),
    ConfigureEndpoint(ConfigureEndpointCommandTrbData),
    EvaluateContext(EvaluateContextCommandTrbData),
    ResetEndpoint(ResetEndpointCommandTrbData),
    StopEndpoint(StopEndpointCommandTrbData),
    SetTrDequeuePointer(SetTrDequeuePointerCommandTrbData),
    ResetDevice(ResetDeviceCommandTrbData),
    ForceHeader,
    Unrecognized(RawTrbBuffer, TrbParseError),
}

impl CommandTrbVariant {
    /// Parse command-specific TRB data from a 16-byte buffer.
    ///
    /// If any errors occur during parsing, the function returns
    /// `CommandTrbVariant::Unrecognized`. Otherwise, it returns the variant
    /// including all relevant data that was encoded in the TRB buffer.
    ///
    /// # Limitations
    ///
    /// While this function can parse all available Command TRB types, it does
    /// not parse all of them in full detail. If the function returns only the
    /// enum variant without an associated struct, the parsing for the
    /// particular command is not yet implemented. NoOpCommand and EnableSlotCommand
    /// are exceptions, because the TRB does not contain any additional information.
    pub fn parse(bytes: RawTrbBuffer) -> Self {
        let trb_type = bytes[13] >> 2;
        match trb_type {
            trb_types::NO_OP_COMMAND => Self::NoOp,
            // EnableSlotCommand does not contain information apart from the
            // type; thus, no further parsing is necessary and we can just
            // return the enum variant.
            trb_types::ENABLE_SLOT_COMMAND => Self::EnableSlot,
            trb_types::DISABLE_SLOT_COMMAND => parse(Self::DisableSlot, bytes),
            trb_types::ADDRESS_DEVICE_COMMAND => parse(Self::AddressDevice, bytes),
            trb_types::CONFIGURE_ENDPOINT_COMMAND => parse(Self::ConfigureEndpoint, bytes),
            trb_types::EVALUATE_CONTEXT_COMMAND => parse(Self::EvaluateContext, bytes),
            trb_types::RESET_ENDPOINT_COMMAND => parse(Self::ResetEndpoint, bytes),
            trb_types::STOP_ENDPOINT_COMMAND => parse(Self::StopEndpoint, bytes),
            trb_types::SET_TR_DEQUEUE_POINTER_COMMAND => parse(Self::SetTrDequeuePointer, bytes),
            trb_types::RESET_DEVICE_COMMAND => parse(Self::ResetDevice, bytes),
            trb_types::FORCE_EVENT_COMMAND => Self::Unrecognized(
                bytes,
                TrbParseError::UnsupportedOptionalCommand(18, "Force Event Command".to_string()),
            ),
            trb_types::NEGOTIATE_BANDWIDTH_COMMAND => Self::Unrecognized(
                bytes,
                TrbParseError::UnsupportedOptionalCommand(
                    19,
                    "Negotiate Bandwidth Command".to_string(),
                ),
            ),
            trb_types::SET_LATENCY_TOLERANCE_VALUE_COMMAND => Self::Unrecognized(
                bytes,
                TrbParseError::UnsupportedOptionalCommand(
                    20,
                    "Set Latency Tolerance Value Command".to_string(),
                ),
            ),
            trb_types::GET_PORT_BANDWIDTH_COMMAND => Self::Unrecognized(
                bytes,
                TrbParseError::UnsupportedOptionalCommand(
                    21,
                    "Get Port Bandwidth Command".to_string(),
                ),
            ),
            trb_types::FORCE_HEADER_COMMAND => Self::ForceHeader,
            trb_type => Self::Unrecognized(bytes, TrbParseError::UnknownTrbType(trb_type)),
        }
    }
}

/// Link TRB data structure.
///
/// See XHCI specification Section 6.4.4.1 for detailed descriptions
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkTrb {
    /// The address of the next ring segment.
    pub ring_segment_pointer: u64,
    /// The flag that indicates whether to toggle the cycle bit.
    pub toggle_cycle: bool,
    pub interrupt_on_completion: bool,
}

impl LinkTrb {
    /// Parse data of a Link TRB.
    pub fn parse(trb_bytes: RawTrbBuffer) -> Option<Self> {
        let trb_type = trb_bytes[13] >> 2;
        if trb_type != trb_types::LINK {
            return None;
        }

        // SAFETY: range matches array length
        let rsp_bytes: [u8; 8] = trb_bytes[0..8].try_into().unwrap();
        let mut ring_segment_pointer = u64::from_le_bytes(rsp_bytes);

        let toggle_cycle = trb_bytes[12] & 0x2 != 0;
        let interrupt_on_completion = trb_bytes[12] & 0x20 != 0;

        // the lowest four bit of the pointer are RsvdZ to ensure 16-byte
        // alignment.
        if ring_segment_pointer & 0xf != 0 {
            warn!("RsvdZ violation in link TRB");
            ring_segment_pointer &= !0xf;
        }

        Some(Self {
            ring_segment_pointer,
            toggle_cycle,
            interrupt_on_completion,
        })
    }
}

/// Disable Slot Command TRB data structure.
///
/// See XHCI specification Section 6.4.3.3 for detailed field descriptions.
#[derive(Debug, PartialEq, Eq)]
pub struct DisableSlotCommandTrbData {
    /// The associated Slot ID
    pub slot_id: u8,
}

impl TrbData for DisableSlotCommandTrbData {
    /// Parse data of a Disable Slot Command TRB.
    ///
    /// Only `CommandTrb::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects all RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::DISABLE_SLOT_COMMAND,
            trb_type,
            "DisableSlotCommandTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        let slot_id = trb_bytes[15];

        Ok(Self { slot_id })
    }
}

/// Address Device Command TRB data structure.
///
/// See XHCI specification Section 6.4.3.4 for detailed field descriptions.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct AddressDeviceCommandTrbData {
    /// The address of the input context.
    pub input_context_pointer: u64,
    /// The flag that indicates whether to send a USB SET_ADDRESS request to the
    /// device.
    pub block_set_address_request: bool,
    /// The associated Slot ID
    pub slot_id: u8,
}

impl TrbData for AddressDeviceCommandTrbData {
    /// Parse data of a Address Device Command TRB.
    ///
    /// Only `CommandTrb::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects all RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::ADDRESS_DEVICE_COMMAND,
            trb_type,
            "AddressDeviceCommandTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        // SAFETY: range matches array length
        let icp_bytes: [u8; 8] = trb_bytes[0..8].try_into().unwrap();
        let input_context_pointer = u64::from_le_bytes(icp_bytes);

        // the lowest four bit of the pointer are RsvdZ to ensure 16-byte
        // alignment.
        if input_context_pointer & 0xf != 0 {
            return Err(TrbParseError::RsvdZViolation);
        }

        let block_set_address_request = trb_bytes[13] & 0x2 != 0;
        let slot_id = trb_bytes[15];

        Ok(Self {
            input_context_pointer,
            block_set_address_request,
            slot_id,
        })
    }
}

/// Configure Endpoint Command TRB data structure.
///
/// See XHCI specification Section 6.4.3.5 for detailed field descriptions.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct ConfigureEndpointCommandTrbData {
    pub input_context_pointer: u64,
    pub deconfigure: bool,
    pub slot_id: u8,
}

impl TrbData for ConfigureEndpointCommandTrbData {
    /// Parse data of a Configure Endpoint Command TRB.
    ///
    /// Only `CommandTrb::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects all RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::CONFIGURE_ENDPOINT_COMMAND,
            trb_type,
            "ConfigureEndpointCommandTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        // SAFETY: range matches array length
        let icp_bytes: [u8; 8] = trb_bytes[0..8].try_into().unwrap();
        let input_context_pointer = u64::from_le_bytes(icp_bytes);

        // the lowest four bit of the pointer are RsvdZ to ensure 16-byte
        // alignment.
        if input_context_pointer & 0xf != 0 {
            return Err(TrbParseError::RsvdZViolation);
        }

        let deconfigure = trb_bytes[13] & 0x2 != 0;
        let slot_id = trb_bytes[15];

        Ok(Self {
            input_context_pointer,
            deconfigure,
            slot_id,
        })
    }
}

/// Evaluate Context Command TRB data structure.
///
/// See XHCI specification Section 6.4.3.6 for detailed field descriptions.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct EvaluateContextCommandTrbData {
    pub input_context_pointer: u64,
    pub slot_id: u8,
}

impl TrbData for EvaluateContextCommandTrbData {
    /// Parse data of a Evaluate Context Command TRB.
    ///
    /// Only `CommandTrb::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects all RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::EVALUATE_CONTEXT_COMMAND,
            trb_type,
            "EvaluateContextCommandTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        // SAFETY: range matches array length
        let icp_bytes: [u8; 8] = trb_bytes[0..8].try_into().unwrap();
        let input_context_pointer = u64::from_le_bytes(icp_bytes);

        // the lowest four bit of the pointer are RsvdZ to ensure 16-byte
        // alignment.
        if input_context_pointer & 0xf != 0 {
            return Err(TrbParseError::RsvdZViolation);
        }

        let slot_id = trb_bytes[15];

        Ok(Self {
            input_context_pointer,
            slot_id,
        })
    }
}

/// Reset Endpoint Command TRB data structure.
///
/// See XHCI specification Section 6.4.3.7 for detailed field descriptions.
#[derive(Debug, PartialEq, Eq)]
pub struct ResetEndpointCommandTrbData {
    pub slot_id: u8,
    pub endpoint_id: u8,
}

impl TrbData for ResetEndpointCommandTrbData {
    /// Parse data of a Reset Endpoint Command TRB.
    ///
    /// Only `CommandTrb::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects all RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::RESET_ENDPOINT_COMMAND,
            trb_type,
            "ResetEndpointCommandTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        let endpoint_id = trb_bytes[14] & 0x1f;
        let slot_id = trb_bytes[15];

        Ok(Self {
            slot_id,
            endpoint_id,
        })
    }
}

/// Stop Endpoint Command TRB data structure.
///
/// See XHCI specification Section 6.4.3.8 for detailed field descriptions.
#[derive(Debug, PartialEq, Eq)]
pub struct StopEndpointCommandTrbData {
    /// The endpoint to stop.
    pub endpoint_id: u8,
    /// The associated Slot ID.
    pub slot_id: u8,
}

impl TrbData for StopEndpointCommandTrbData {
    /// Parse data of a Stop Endpoint Command TRB.
    ///
    /// Only `CommandTrb::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects all RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::STOP_ENDPOINT_COMMAND,
            trb_type,
            "StopEndpointCommandTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        let endpoint_id = trb_bytes[14] & 0x1f;
        let slot_id = trb_bytes[15];

        Ok(Self {
            endpoint_id,
            slot_id,
        })
    }
}

/// Set TR Dequeue Pointer Command TRB data structure.
///
/// See XHCI specification Section 6.4.3.9 for detailed field descriptions.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct SetTrDequeuePointerCommandTrbData {
    /// The value of the xHC Consumer Cycle State referenced by the TR Dequeue pointer.
    pub dequeue_cycle_state: bool,
    /// If a stream_id is set, identifies the type of the Stream Context, otherwise 0.
    pub stream_context_type: u8,
    /// Base address to be written to the TR Dequeue Pointer Field in the target Endpoint or Stream Context.
    pub dequeue_pointer: u64,
    /// If streams enabled, identifies the Stream Context that receives the TR Dequeue Pointer.
    pub stream_id: u16,
    /// The target endpoint to receive the new pointer.
    pub endpoint_id: u8,
    /// The associated Slot ID.
    pub slot_id: u8,
}

impl TrbData for SetTrDequeuePointerCommandTrbData {
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let dequeue_cycle_state = trb_bytes[0] & 1 != 0;
        let stream_context_type = trb_bytes[0] & 0xe;

        // SAFETY: range matches array length
        let mut dequeue_pointer_bytes: [u8; 8] = trb_bytes[0..8].try_into().unwrap();
        dequeue_pointer_bytes[0] &= 0xf0;
        let dequeue_pointer = u64::from_le_bytes(dequeue_pointer_bytes);

        // SAFETY: range matches array length
        let stream_id_bytes: [u8; 2] = trb_bytes[11..13].try_into().unwrap();
        let stream_id = u16::from_le_bytes(stream_id_bytes);

        let endpoint_id = trb_bytes[14] & 0x1f;
        let slot_id = trb_bytes[15];

        Ok(Self {
            dequeue_cycle_state,
            stream_context_type,
            dequeue_pointer,
            stream_id,
            endpoint_id,
            slot_id,
        })
    }
}

/// Reset Device Command TRB data structure.
///
/// See XHCI specification Section 6.4.3.10 for detailed field descriptions.
#[derive(Debug, PartialEq, Eq)]
pub struct ResetDeviceCommandTrbData {
    /// The slot ID associated with this command.
    pub slot_id: u8,
}

impl TrbData for ResetDeviceCommandTrbData {
    /// Parse data of a Reset Device Command TRB.
    ///
    /// Only `CommandTrb::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects all RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::RESET_DEVICE_COMMAND,
            trb_type,
            "ResetDeviceCommandTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        let slot_id = trb_bytes[15];

        Ok(Self { slot_id })
    }
}

/// Represents a TRB that the driver can place on a transfer ring.
///
/// See XHCI specification Section 6.4.1 for detailed transfer TRB type descriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferTrbVariant {
    Normal(NormalTrb),
    SetupStage(SetupStageTrb),
    DataStage(DataStageTrb),
    StatusStage(StatusStageTrb),
    Isoch(IsochTrb),
    EventData(EventDataTrb),
    NoOp(NoOpTrb),
    Unrecognized(RawTrbBuffer, TrbParseError),
}

impl TransferTrbVariant {
    /// Parse transfer-specific TRB data from a 16-byte buffer.
    ///
    /// If any errors occur during parsing, the function returns
    /// `TransferTrbVariant::Unrecognized`. Otherwise, it returns the variant
    /// including all relevant data that was encoded in the TRB buffer.
    ///
    /// # Limitations
    ///
    /// While this function can parse all available Transfer TRB types, it does
    /// not parse all of them in full detail. If the function returns only the
    /// enum variant without an associated struct, the parsing for the
    /// particular command is not yet implemented.
    pub fn parse(bytes: RawTrbBuffer) -> Self {
        let trb_type = bytes[13] >> 2;
        match trb_type {
            trb_types::NORMAL => parse(Self::Normal, bytes),
            trb_types::SETUP_STAGE => parse(Self::SetupStage, bytes),
            trb_types::DATA_STAGE => parse(Self::DataStage, bytes),
            trb_types::STATUS_STAGE => parse(Self::StatusStage, bytes),
            trb_types::ISOCH => parse(Self::Isoch, bytes),
            trb_types::EVENT_DATA => parse(Self::EventData, bytes),
            trb_types::NO_OP => parse(Self::NoOp, bytes),
            trb_type => Self::Unrecognized(bytes, TrbParseError::UnknownTrbType(trb_type)),
        }
    }
}

/// All necessary information of a data source/target for DMA or immediate data.
pub trait TrbDmaInfo {
    fn data_pointer(&self) -> u64;
    fn transfer_length(&self) -> u32;
    fn has_immediate_data(&self) -> bool;
    fn has_interrupt_on_short(&self) -> bool;
    fn has_interrupt_on_completion(&self) -> bool;
}

/// Normal TRB data structure (simplified representation).
///
/// This struct contains only the commonly used fields from the Normal TRB.
/// See XHCI specification Section 6.4.1.1 for the complete TRB layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalTrb {
    pub data_pointer: u64,
    /// 17 Bit
    pub transfer_length: u32,
    pub interrupt_on_short: bool,
    pub chain: bool,
    pub interrupt_on_completion: bool,
    pub immediate_data: bool,
}

impl TrbData for NormalTrb {
    /// Parse data of a Normal TRB.
    ///
    /// Only `TransferTrbVariant::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::NORMAL,
            trb_type,
            "SetupStageTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        // SAFETY: range matches array length
        let dp_bytes: [u8; 8] = trb_bytes[0..8].try_into().unwrap();
        let data_pointer = u64::from_le_bytes(dp_bytes);

        let tl_bytes: [u8; 4] = [trb_bytes[8], trb_bytes[9], trb_bytes[10] & 0x01, 0];
        let transfer_length = u32::from_le_bytes(tl_bytes);

        let interrupt_on_short = trb_bytes[12] & 0x04 != 0;
        let chain = trb_bytes[12] & 0x10 != 0;
        let interrupt_on_completion = trb_bytes[12] & 0x20 != 0;
        let immediate_data = trb_bytes[12] & 0x40 != 0;

        Ok(Self {
            data_pointer,
            transfer_length,
            interrupt_on_short,
            chain,
            interrupt_on_completion,
            immediate_data,
        })
    }
}

impl TrbDmaInfo for NormalTrb {
    fn data_pointer(&self) -> u64 {
        self.data_pointer
    }
    fn transfer_length(&self) -> u32 {
        self.transfer_length
    }
    fn has_immediate_data(&self) -> bool {
        self.immediate_data
    }
    fn has_interrupt_on_short(&self) -> bool {
        self.interrupt_on_short
    }
    fn has_interrupt_on_completion(&self) -> bool {
        self.interrupt_on_completion
    }
}

/// Isoch TRB data structure: the first TRB of an isochronous TD.
///
/// The data related fields have the same layout as in the Normal TRB.
/// See XHCI specification Section 6.4.1.3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsochTrb {
    pub data_pointer: u64,
    /// 17 Bit
    pub transfer_length: u32,
    pub interrupt_on_short: bool,
    pub chain: bool,
    pub interrupt_on_completion: bool,
    pub immediate_data: bool,
    /// Frame ID (11 bit), only meaningful without SIA
    pub frame_id: u16,
    /// Start Isoch ASAP
    pub start_isoch_asap: bool,
}

impl TrbData for IsochTrb {
    /// Parse data of an Isoch TRB.
    ///
    /// Only `TransferTrbVariant::try_from` should call this function.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::ISOCH,
            trb_type,
            "IsochTrb::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        // SAFETY: range matches array length
        let dp_bytes: [u8; 8] = trb_bytes[0..8].try_into().unwrap();
        let data_pointer = u64::from_le_bytes(dp_bytes);

        let tl_bytes: [u8; 4] = [trb_bytes[8], trb_bytes[9], trb_bytes[10] & 0x01, 0];
        let transfer_length = u32::from_le_bytes(tl_bytes);

        let interrupt_on_short = trb_bytes[12] & 0x04 != 0;
        let chain = trb_bytes[12] & 0x10 != 0;
        let interrupt_on_completion = trb_bytes[12] & 0x20 != 0;
        let immediate_data = trb_bytes[12] & 0x40 != 0;
        // Frame ID: bits 30:20 of the control dword
        let control =
            u32::from_le_bytes([trb_bytes[12], trb_bytes[13], trb_bytes[14], trb_bytes[15]]);
        let frame_id = ((control >> 20) & 0x7ff) as u16;
        let start_isoch_asap = control & (1 << 31) != 0;

        Ok(Self {
            data_pointer,
            transfer_length,
            interrupt_on_short,
            chain,
            interrupt_on_completion,
            immediate_data,
            frame_id,
            start_isoch_asap,
        })
    }
}

/// Setup Stage TRB data structure.
///
/// See XHCI specification Section 6.4.1.2.1 for detailed field descriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupStageTrb {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    /// wLength
    pub length: u16,
    pub interrupt_on_completion: bool,
}

impl TrbData for SetupStageTrb {
    /// Parse data of a Setup Stage TRB.
    ///
    /// Only `TransferTrbVariant::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::SETUP_STAGE,
            trb_type,
            "SetupStageTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        let request_type = trb_bytes[0];
        let request = trb_bytes[1];
        let value = trb_bytes[2] as u16 + ((trb_bytes[3] as u16) << 8);
        let index = trb_bytes[4] as u16 + ((trb_bytes[5] as u16) << 8);
        let length = trb_bytes[6] as u16 + ((trb_bytes[7] as u16) << 8);
        let interrupt_on_completion = trb_bytes[12] & 0x20 != 0;

        Ok(Self {
            request_type,
            request,
            value,
            index,
            length,
            interrupt_on_completion,
        })
    }
}

/// Data Stage TRB data structure.
///
/// See XHCI specification Section 6.4.1.2.2 for detailed field descriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataStageTrb {
    pub data_pointer: u64,
    /// 17 Bit
    pub transfer_length: u32,
    pub chain: bool,
    pub interrupt_on_completion: bool,
    pub interrupt_on_short: bool,
    pub immediate_data: bool,
    pub direction: bool,
}

impl TrbData for DataStageTrb {
    /// Parse data of a Data Stage TRB.
    ///
    /// Only `TransferTrbVariant::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::DATA_STAGE,
            trb_type,
            "DataStageTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        // SAFETY: range matches array length
        let dp_bytes: [u8; 8] = trb_bytes[0..8].try_into().unwrap();
        let data_pointer = u64::from_le_bytes(dp_bytes);

        let tl_bytes: [u8; 4] = [trb_bytes[8], trb_bytes[9], trb_bytes[10] & 0x01, 0];
        let transfer_length = u32::from_le_bytes(tl_bytes);

        let interrupt_on_short = trb_bytes[12] & 0x04 != 0;
        let chain = trb_bytes[12] & 0x10 != 0;
        let interrupt_on_completion = trb_bytes[12] & 0x20 != 0;
        let immediate_data = trb_bytes[12] & 0x40 != 0;

        let direction = trb_bytes[14] & 0x1 != 0;

        Ok(Self {
            data_pointer,
            transfer_length,
            interrupt_on_short,
            chain,
            interrupt_on_completion,
            immediate_data,
            direction,
        })
    }
}

impl TrbDmaInfo for DataStageTrb {
    fn data_pointer(&self) -> u64 {
        self.data_pointer
    }
    fn transfer_length(&self) -> u32 {
        self.transfer_length
    }
    fn has_immediate_data(&self) -> bool {
        self.immediate_data
    }
    fn has_interrupt_on_short(&self) -> bool {
        self.interrupt_on_short
    }
    fn has_interrupt_on_completion(&self) -> bool {
        self.interrupt_on_completion
    }
}

/// Status Stage TRB data structure.
///
/// See XHCI specification Section 6.4.1.2.3 for detailed field descriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusStageTrb {
    pub chain: bool,
    pub interrupt_on_completion: bool,
    pub direction: bool,
}

impl TrbData for StatusStageTrb {
    /// Parse data of a Status Stage TRB.
    ///
    /// Only `TransferTrbVariant::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::STATUS_STAGE,
            trb_type,
            "StatusStageTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        let chain = trb_bytes[12] & 0x10 != 0;
        let interrupt_on_completion = trb_bytes[12] & 0x20 != 0;
        let direction = trb_bytes[14] & 0x1 != 0;

        Ok(Self {
            chain,
            interrupt_on_completion,
            direction,
        })
    }
}

/// Event Data TRB data structure.
///
/// See XHCI specification Section 6.4.4.2 for detailed field descriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventDataTrb {
    pub event_data: u64,
    pub chain: bool,
    pub interrupt_on_completion: bool,
}

impl TrbData for EventDataTrb {
    /// Parse data of a Event Data TRB.
    ///
    /// Only `TransferTrbVariant::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::EVENT_DATA,
            trb_type,
            "EventDataTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        // SAFETY: range matches array length
        let ed_bytes: [u8; 8] = trb_bytes[0..8].try_into().unwrap();
        let event_data = u64::from_le_bytes(ed_bytes);

        let chain = trb_bytes[12] & 0x10 != 0;
        let interrupt_on_completion = trb_bytes[12] & 0x20 != 0;

        Ok(Self {
            event_data,
            chain,
            interrupt_on_completion,
        })
    }
}

/// NoOp TRB data structure.
///
/// See XHCI specification Section 6.4.1.4 for the complete TRB layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoOpTrb {
    pub chain: bool,
    pub interrupt_on_completion: bool,
}

impl TrbData for NoOpTrb {
    /// Parse data of a NoOp TRB.
    ///
    /// Only `TransferTrbVariant::try_from` should call this function.
    ///
    /// # Limitations
    ///
    /// The function currently does not check if the slice respects RsvdZ
    /// fields.
    fn parse(trb_bytes: RawTrbBuffer) -> Result<Self, TrbParseError> {
        let trb_type = trb_bytes[13] >> 2;
        assert_eq!(
            trb_types::NO_OP,
            trb_type,
            "NoOpTrbData::parse called on TRB data with incorrect TRB type ({trb_type:#x})"
        );

        let chain = trb_bytes[12] & 0x10 != 0;
        if chain {
            // specification chapter 4.11.7
            // "[...] software shall never set the Chain bit of a No Op TRB t o '1' [...]"
            warn!("Encountered chain bit on NoOp TRB");
        }
        let interrupt_on_completion = trb_bytes[12] & 0x20 != 0;

        Ok(Self {
            chain,
            interrupt_on_completion,
        })
    }
}

/// Custom error type to represent errors in TRB parsing.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum TrbParseError {
    #[error("TRB type {0} refers to \"{1}\", which is optional and not supported.")]
    UnsupportedOptionalCommand(u8, String),
    #[error("TRB type {0} does not refer to any command.")]
    UnknownTrbType(u8),
    #[error("Detected a non-zero value in a RsvdZ field")]
    RsvdZViolation,
}

#[derive(Debug, Clone)]
pub struct SupportedEndpointTrb<T>
where
    T: TryFrom<TransferTrbVariant, Error = TransferTrbVariant>,
{
    pub variant: T,
    pub addr: u64,
    pub cycle_bit: bool,
}

impl<T> SupportedEndpointTrb<T>
where
    T: TryFrom<TransferTrbVariant, Error = TransferTrbVariant>,
{
    pub fn new(addr: u64, trb_buffer: [u8; 16]) -> Result<Self, TransferTrbVariant> {
        let cycle_bit = trb_buffer[12] & 0x1 != 0;
        let trb = TransferTrbVariant::parse(trb_buffer);
        let variant = T::try_from(trb)?;

        Ok(Self {
            variant,
            addr,
            cycle_bit,
        })
    }
}

#[cfg(test)]
pub mod testutils {
    use super::*;

    /// This Builder simplifies creating RawTrb and prevents some easy mistakes when
    /// manually writing the correct value at the corresponding index of the buffers.
    pub struct RawTrbBuilder {
        pub address: u64,
        pub buffer: RawTrbBuffer,
    }
    impl RawTrbBuilder {
        const ISP: u8 = 0x4;
        const CH: u8 = 0x10;
        const IOC: u8 = 0x20;
        const IDT: u8 = 0x40;
        const DIR: u8 = 0x1;
        const C: u8 = 0x1;
        const TC: u8 = 0x2;

        pub fn new(address: u64) -> Self {
            Self {
                address,
                buffer: [0; 16],
            }
        }

        /// setup stage trb exclusive field: bmRequestType
        pub fn with_setup_type(mut self, value: u8) -> Self {
            self.buffer[0] = value;
            self
        }

        /// setup stage trb exclusive field: wLength
        pub fn with_setup_wlength(mut self, value: u16) -> Self {
            let value_bytes: [u8; 2] = value.to_le_bytes();
            self.buffer[6..(2 + 6)].copy_from_slice(&value_bytes);
            self
        }

        /// first 8 bytes of the trb
        pub fn with_data_pointer(mut self, value: u64) -> Self {
            let value_bytes: [u8; 8] = value.to_le_bytes();
            self.buffer[..8].copy_from_slice(&value_bytes);
            self
        }

        /// byte index 8 & 9 & 1 Bit of 10th
        pub fn with_trb_transfer_length(mut self, length: u32) -> Self {
            let length_bytes: [u8; 4] = length.to_le_bytes();
            self.buffer[8..(2 + 8)].copy_from_slice(&length_bytes[0..2]);
            self.buffer[10] = length_bytes[2] & 0b1;
            self
        }

        /// for event trb
        pub fn with_completion_code(mut self, completion_code: CompletionCode) -> Self {
            let completion_code_byte: u8 = completion_code.into();
            self.buffer[11] |= completion_code_byte;
            self
        }

        pub fn with_interrupt_on_short(mut self) -> Self {
            self.buffer[12] |= Self::ISP;
            self
        }

        pub fn with_chain(mut self) -> Self {
            self.buffer[12] |= Self::CH;
            self
        }

        pub fn with_interrupt_on_completion(mut self) -> Self {
            self.buffer[12] |= Self::IOC;
            self
        }

        pub fn with_immediate_data(mut self) -> Self {
            self.buffer[12] |= Self::IDT;
            self
        }

        pub fn with_trb_type(mut self, trb_type: u8) -> Self {
            self.buffer[13] |= trb_type << 2;
            self
        }

        /// for data stage and status stage trb
        ///
        /// if DIR { IN } else { OUT }
        pub fn with_direction(mut self) -> Self {
            self.buffer[14] |= Self::DIR;
            self
        }

        pub fn with_cycle(mut self) -> Self {
            self.buffer[12] |= Self::C;
            self
        }

        /// for link trb
        pub fn with_toggle_cycle(mut self) -> Self {
            self.buffer[12] |= Self::TC;
            self
        }

        /// absolute write to an arbitrary byte index
        pub fn with_byte(mut self, index: usize, value: u8) -> Self {
            assert!(index < self.buffer.len());
            self.buffer[index] = value;
            self
        }

        pub fn build(self) -> RawTrb {
            RawTrb {
                address: self.address,
                buffer: self.buffer,
            }
        }
    }

    mod tests {
        use super::*;

        #[test]
        fn build_normal_trb_as_raw_trb() {
            let normal = RawTrbBuilder::new(0x10)
                .with_data_pointer(0x1122334455667788)
                .with_trb_transfer_length(2048)
                .with_interrupt_on_completion()
                .with_chain()
                .with_trb_type(trb_types::NORMAL)
                .build();
            let expect = RawTrb {
                address: 0x10,
                buffer: [
                    0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0, 0x8, 0, 0, 0x30, 0x4, 0, 0,
                ],
            };
            assert_eq!(normal, expect);
        }

        #[test]
        fn build_normal_trb_as_raw_trb_with_max_length() {
            let normal = RawTrbBuilder::new(0x10)
                .with_data_pointer(0x1122334455667788)
                // this is the fields maximum value not the as per specification allowed maximum value of 0x1_0000
                .with_trb_transfer_length(0x1_ffff)
                .with_interrupt_on_completion()
                .with_chain()
                .with_trb_type(trb_types::NORMAL)
                .build();
            let expect = RawTrb {
                address: 0x10,
                buffer: [
                    0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xff, 0xff, 0x1, 0, 0x30, 0x4,
                    0, 0,
                ],
            };
            assert_eq!(normal, expect);
        }

        #[test]
        fn build_control_in_setup_stage_as_raw_trb() {
            let setup_stage = RawTrbBuilder::new(0x10)
                .with_setup_type(0x80)
                .with_setup_wlength(512)
                .with_trb_transfer_length(1024)
                .with_immediate_data()
                .with_interrupt_on_completion()
                .with_trb_type(trb_types::SETUP_STAGE)
                .with_byte(14, 0x3) // TRT: IN Data Stage
                .build();
            let expect = RawTrb {
                address: 0x10,
                buffer: [0x80, 0, 0, 0, 0, 0, 0, 0x2, 0, 0x4, 0, 0, 0x60, 0x8, 0x3, 0],
            };
            assert_eq!(setup_stage, expect);
        }

        #[test]
        fn build_control_in_data_stage_as_raw_trb() {
            let data_stage = RawTrbBuilder::new(0x10)
                .with_data_pointer(0x112233445566)
                .with_immediate_data()
                .with_interrupt_on_completion()
                .with_trb_type(trb_types::DATA_STAGE)
                .with_direction()
                .build();
            let expect = RawTrb {
                address: 0x10,
                buffer: [
                    0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0, 0, 0, 0, 0, 0, 0x60, 0xc, 0x1, 0,
                ],
            };
            assert_eq!(data_stage, expect);
        }

        #[test]
        fn build_control_in_status_stage_as_raw_trb() {
            let status_stage = RawTrbBuilder::new(0x10)
                .with_interrupt_on_completion()
                .with_chain()
                .with_trb_type(trb_types::STATUS_STAGE)
                .with_direction()
                .build();
            let expect = RawTrb {
                address: 0x10,
                buffer: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x30, 0x10, 0x1, 0],
            };
            assert_eq!(status_stage, expect);
        }

        #[test]
        fn build_event_data_as_raw_trb() {
            let event_data = RawTrbBuilder::new(0x10)
                .with_data_pointer(0xe4e117da7a)
                .with_interrupt_on_completion()
                .with_trb_type(trb_types::EVENT_DATA)
                .with_direction()
                .build();
            let expect = RawTrb {
                address: 0x10,
                buffer: [
                    0x7a, 0xda, 0x17, 0xe1, 0xe4, 0, 0, 0, 0, 0, 0, 0, 0x20, 0x1c, 0x1, 0,
                ],
            };
            assert_eq!(event_data, expect);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_link_trb() {
        let trb_bytes = [
            0x80, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0x00, 0x00, 0x00, 0x22, 0x18,
            0x00, 0x00,
        ];
        let expected = Some(LinkTrb {
            ring_segment_pointer: 0x1122334455667780,
            toggle_cycle: true,
            interrupt_on_completion: true,
        });
        assert_eq!(LinkTrb::parse(trb_bytes), expected);
    }

    #[test]
    fn parse_enable_slot_command_trb() {
        let trb_bytes = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24,
            0x00, 0x00,
        ];
        let expected = CommandTrbVariant::EnableSlot;
        assert_eq!(CommandTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn parse_address_device_command_trb() {
        let trb_bytes = [
            0x80, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0x00, 0x00, 0x00, 0x02, 0x2e,
            0x00, 0x13,
        ];
        let expected = CommandTrbVariant::AddressDevice(AddressDeviceCommandTrbData {
            input_context_pointer: 0x1122334455667780,
            block_set_address_request: true,
            slot_id: 0x13,
        });
        assert_eq!(CommandTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn parse_configure_endpoint_command_trb() {
        let trb_bytes = [
            0x80, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0x00, 0x00, 0x00, 0x02, 0x32,
            0x00, 0x13,
        ];
        let expected = CommandTrbVariant::ConfigureEndpoint(ConfigureEndpointCommandTrbData {
            input_context_pointer: 0x1122334455667780,
            deconfigure: true,
            slot_id: 0x13,
        });
        assert_eq!(CommandTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn parse_stop_endpoint_command_trb() {
        let trb_bytes = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3c,
            0x02, 0x10,
        ];
        let expected = CommandTrbVariant::StopEndpoint(StopEndpointCommandTrbData {
            endpoint_id: 0x02,
            slot_id: 0x10,
        });
        assert_eq!(CommandTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn parse_reset_endpoint_command_trb() {
        let trb_bytes = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x38,
            0x02, 0x10,
        ];
        let expected = CommandTrbVariant::ResetEndpoint(ResetEndpointCommandTrbData {
            endpoint_id: 0x02,
            slot_id: 0x10,
        });
        assert_eq!(CommandTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn command_completion_event_trb() {
        let trb = EventTrb::new_command_completion_event_trb(
            0x1122334455667780,
            0xaabbcc,
            CompletionCode::Success,
            2,
        );
        assert_eq!(
            [
                0x80, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xcc, 0xbb, 0xaa, 0x01, 0x01, 0x84,
                0x00, 0x02,
            ],
            trb.to_bytes(true),
        );
    }

    #[test]
    fn port_status_change_event_trb() {
        let trb = EventTrb::new_port_status_change_event_trb(2);
        assert_eq!(
            [
                0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x88,
                0x00, 0x00,
            ],
            trb.to_bytes(true),
        );
    }

    #[test]
    fn test_parse_normal_trb() {
        let trb_bytes = [
            0x11, 0x22, 0x44, 0x33, 0x66, 0x55, 0x88, 0x77, 0x12, 0x34, 0x00, 0x00, 0x34, 0x04,
            0x00, 0x00,
        ];
        let expected = TransferTrbVariant::Normal(NormalTrb {
            data_pointer: 0x7788556633442211,
            transfer_length: 0x3412,
            chain: true,
            interrupt_on_completion: true,
            interrupt_on_short: true,
            immediate_data: false,
        });
        assert_eq!(TransferTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn test_parse_isoch_trb() {
        // control dword: SIA, Frame ID 0x123, type Isoch, IOC, ISP, cycle bit
        let trb_bytes = [
            0x11, 0x22, 0x44, 0x33, 0x66, 0x55, 0x88, 0x77, 0x00, 0x04, 0x01, 0x00, 0x25, 0x14,
            0x30, 0x92,
        ];
        let expected = TransferTrbVariant::Isoch(IsochTrb {
            data_pointer: 0x7788556633442211,
            transfer_length: 0x10400,
            interrupt_on_short: true,
            chain: false,
            interrupt_on_completion: true,
            immediate_data: false,
            frame_id: 0x123,
            start_isoch_asap: true,
        });
        assert_eq!(TransferTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn test_parse_setup_stage_trb() {
        let trb_bytes = [
            0x11, 0x22, 0x44, 0x33, 0x66, 0x55, 0x88, 0x77, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08,
            0x00, 0x00,
        ];
        let expected = TransferTrbVariant::SetupStage(SetupStageTrb {
            request_type: 0x11,
            request: 0x22,
            value: 0x3344,
            index: 0x5566,
            length: 0x7788,
            interrupt_on_completion: false,
        });
        assert_eq!(TransferTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn test_parse_data_stage_trb() {
        let trb_bytes = [
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x10, 0x00, 0x00, 0x00, 0x00, 0x0c,
            0x00, 0x00,
        ];
        let expected = TransferTrbVariant::DataStage(DataStageTrb {
            data_pointer: 0x1122334455667788,
            transfer_length: 0x0010,
            interrupt_on_short: false,
            chain: false,
            interrupt_on_completion: false,
            immediate_data: false,
            direction: false,
        });
        assert_eq!(TransferTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn test_parse_status_stage_trb() {
        let trb_bytes = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x10,
            0x01, 0x00,
        ];
        let expected = TransferTrbVariant::StatusStage(StatusStageTrb {
            chain: true,
            interrupt_on_completion: true,
            direction: true,
        });
        assert_eq!(TransferTrbVariant::parse(trb_bytes), expected);
    }

    #[test]
    fn test_parse_event_data_trb() {
        let trb_bytes = [
            0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x10, 0x00, 0x00, 0x00, 0x30, 0x1c,
            0x00, 0x00,
        ];
        let expected = TransferTrbVariant::EventData(EventDataTrb {
            event_data: 0x1122334455667788,
            chain: true,
            interrupt_on_completion: true,
        });
        assert_eq!(TransferTrbVariant::parse(trb_bytes), expected);
    }
}
