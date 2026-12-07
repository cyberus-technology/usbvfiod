//! A USB device opened through usbfs.
//!
//! [`UsbfsDevice`] owns the usbfs file descriptor. It keeps track of all
//! submitted URBs, reaps their completions in a background task and forwards
//! each completion to whoever submitted the URB. It also manages interface
//! claims, so that the guest can switch configurations and alternate settings.

use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{self, Read, Seek},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    sync::{Mutex, MutexGuard},
};

use tokio::{
    io::{unix::AsyncFd, Interest},
    select,
    sync::oneshot,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::device::xhci::real_device::Speed;

use super::{
    descriptors::{DeviceDescriptors, EndpointDescriptor},
    sys::{self, IsoPacketDesc, Urb},
};

/// The kind of transfer an URB performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrbKind {
    Control,
    Bulk,
    Interrupt,
    Isochronous,
}

impl UrbKind {
    const fn raw(self) -> u8 {
        match self {
            Self::Control => sys::URB_TYPE_CONTROL,
            Self::Bulk => sys::URB_TYPE_BULK,
            Self::Interrupt => sys::URB_TYPE_INTERRUPT,
            Self::Isochronous => sys::URB_TYPE_ISO,
        }
    }
}

/// Outcome of an URB (or of a single packet of an isochronous URB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrbStatus {
    Completed,
    Stall,
    /// The URB was discarded before it completed.
    Cancelled,
    Disconnected,
    /// Any other error, with the (positive) errno.
    Error(i32),
}

impl UrbStatus {
    /// Classify a submission error.
    pub fn from_io_error(error: &io::Error) -> Self {
        match error.raw_os_error() {
            Some(libc::ENODEV) => Self::Disconnected,
            Some(libc::EPIPE) => Self::Stall,
            Some(errno) => Self::Error(errno),
            None => Self::Error(libc::EIO),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IsoPacketResult {
    pub status: UrbStatus,
    pub actual_length: usize,
}

#[derive(Debug)]
pub struct UrbCompletion {
    pub status: UrbStatus,
    pub actual_length: usize,
    /// The buffer that was submitted. For IN transfers it contains the received data.
    pub buffer: Vec<u8>,
    pub iso_packets: Vec<IsoPacketResult>,
}

impl UrbCompletion {
    pub const fn failed(status: UrbStatus) -> Self {
        Self {
            status,
            actual_length: 0,
            buffer: vec![],
            iso_packets: vec![],
        }
    }
}

#[derive(Debug)]
pub struct UrbRequest {
    pub kind: UrbKind,
    pub endpoint: u8,
    pub buffer: Vec<u8>,
    /// Requested length of each packet; only for isochronous URBs.
    pub iso_packet_lengths: Vec<u32>,
}

/// Identifies a submitted URB (the address of its kernel-visible structure).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UrbId(usize);

/// Handle to a submitted URB.
#[derive(Debug)]
pub struct SubmittedUrb {
    pub id: UrbId,
    /// Resolves when the URB was reaped. An error means the device is gone.
    pub completion: oneshot::Receiver<UrbCompletion>,
}

/// Memory for a `struct usbdevfs_urb` followed by its iso packet descriptors.
#[derive(Debug)]
struct UrbStorage(Box<[u64]>);

impl UrbStorage {
    fn new(iso_packets: usize) -> Self {
        let bytes = size_of::<Urb>() + iso_packets * size_of::<IsoPacketDesc>();
        // u64 elements give us the 8-byte alignment that Urb needs. All-zero
        // is a valid bit pattern for both Urb and IsoPacketDesc.
        Self(vec![0u64; bytes.div_ceil(size_of::<u64>())].into_boxed_slice())
    }

    fn urb(&mut self) -> *mut Urb {
        self.0.as_mut_ptr().cast()
    }

    fn iso_descriptors(&mut self) -> *mut IsoPacketDesc {
        // The descriptors directly follow the Urb struct (flexible array member).
        self.urb().wrapping_add(1).cast()
    }
}

#[derive(Debug)]
struct PendingUrb {
    storage: UrbStorage,
    // Only kept alive here because the kernel references it.
    buffer: Vec<u8>,
    responder: Option<oneshot::Sender<UrbCompletion>>,
}

#[derive(Debug, Default)]
struct PendingUrbs {
    urbs: HashMap<UrbId, PendingUrb>,
    /// Set when the reaper stopped. No completions will be delivered anymore.
    closed: bool,
}

#[derive(Debug)]
struct ConfigState {
    descriptors: DeviceDescriptors,
    /// `bConfigurationValue` of the active configuration (0 for unconfigured).
    active_configuration: u8,
    alternate_settings: BTreeMap<u8, u8>,
    claimed_interfaces: Vec<u8>,
}

#[derive(Debug)]
pub struct UsbfsDevice {
    // Field order matters: the file descriptor must be closed (which makes
    // the kernel cancel all URBs) before the URB memory in `pending` is freed.
    fd: AsyncFd<OwnedFd>,
    pending: Mutex<PendingUrbs>,
    config: Mutex<ConfigState>,
    speed: Option<Speed>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding the lock leaves consistent data behind in all our
    // uses, so ignoring poisoning is fine.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

const fn speed_from_raw(raw: i32) -> Option<Speed> {
    match raw {
        sys::speed::LOW => Some(Speed::Low),
        sys::speed::FULL => Some(Speed::Full),
        sys::speed::HIGH | sys::speed::WIRELESS => Some(Speed::High),
        sys::speed::SUPER => Some(Speed::Super),
        sys::speed::SUPER_PLUS => Some(Speed::SuperPlus),
        _ => None,
    }
}

/// Linux' encoding of `dev_t` (see `gnu_dev_major`/`gnu_dev_minor`).
const fn major_minor(rdev: u64) -> (u64, u64) {
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);
    (major, minor)
}

fn read_active_configuration(file: &File) -> u8 {
    let from_sysfs = file.metadata().ok().and_then(|metadata| {
        let (major, minor) = major_minor(metadata.rdev());
        let path = format!("/sys/dev/char/{major}:{minor}/bConfigurationValue");
        std::fs::read_to_string(path)
            .ok()
            // The file is empty for unconfigured devices.
            .map(|value| value.trim().parse().unwrap_or(0))
    });

    from_sysfs.unwrap_or_else(|| {
        debug!("Could not read active configuration from sysfs, asking the device");
        let mut value = [0u8; 1];
        // GET_CONFIGURATION
        match sys::control_in(file.as_fd(), 0x80, 0x08, 0, 0, &mut value) {
            Ok(1) => value[0],
            _ => {
                warn!("Failed to determine active configuration; assuming unconfigured");
                0
            }
        }
    })
}

impl UsbfsDevice {
    /// Take ownership of an opened usbfs device node and claim all interfaces
    /// of the active configuration.
    ///
    /// Must be called within a tokio runtime context.
    pub fn open(mut file: File) -> io::Result<Self> {
        file.rewind()?;
        let mut blob = vec![];
        file.read_to_end(&mut blob)?;
        let descriptors = DeviceDescriptors::parse(&blob);
        let active_configuration = read_active_configuration(&file);
        let speed = sys::get_speed(file.as_fd()).ok().and_then(speed_from_raw);
        debug!(
            "usbfs device: speed {speed:?}, active configuration {active_configuration}, descriptors {descriptors:?}"
        );

        // usbfs signals completed URBs by making the file descriptor writable.
        let fd = OwnedFd::from(file);
        // SAFETY: An OwnedFd always refers to the same open file descriptor,
        // which stays open until the OwnedFd inside the AsyncFd is dropped.
        let fd = unsafe { AsyncFd::register_with_interest(fd, Interest::WRITABLE) }?;

        let device = Self {
            fd,
            pending: Mutex::default(),
            config: Mutex::new(ConfigState {
                descriptors,
                active_configuration,
                alternate_settings: BTreeMap::new(),
                claimed_interfaces: vec![],
            }),
            speed,
        };
        device.claim_interfaces(&mut lock(&device.config));

        Ok(device)
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.fd.get_ref().as_fd()
    }

    pub const fn speed(&self) -> Option<Speed> {
        self.speed
    }

    // ---------------------------------------------------------------------
    // Configuration management
    // ---------------------------------------------------------------------

    fn claim_interfaces(&self, state: &mut ConfigState) {
        state.alternate_settings.clear();
        let Some(config) = state.descriptors.configuration(state.active_configuration) else {
            if state.active_configuration != 0 {
                warn!(
                    "No descriptors for active configuration {}",
                    state.active_configuration
                );
            }
            return;
        };

        for interface in config.interface_numbers() {
            match sys::disconnect_claim(self.fd(), interface) {
                Ok(()) => {
                    debug!("Claimed interface {interface}");
                    state.claimed_interfaces.push(interface);
                    state.alternate_settings.insert(interface, 0);
                }
                Err(err) => warn!("Failed to claim interface {interface}: {err}"),
            }
        }
    }

    fn release_interfaces(&self, state: &mut ConfigState) {
        for interface in state.claimed_interfaces.drain(..) {
            if let Err(err) = sys::release_interface(self.fd(), interface) {
                warn!("Failed to release interface {interface}: {err}");
            }
        }
    }

    /// Perform a SET_CONFIGURATION through the kernel. Blocks.
    pub fn set_configuration(&self, value: u8) -> io::Result<()> {
        let mut state = lock(&self.config);
        info!(
            "Switching configuration from {} to {value}",
            state.active_configuration
        );

        // The kernel refuses to change the configuration while any interface is claimed.
        self.release_interfaces(&mut state);
        let result = sys::set_configuration(self.fd(), value);
        match &result {
            Ok(()) => state.active_configuration = value,
            Err(err) => warn!("SET_CONFIGURATION {value} failed: {err}"),
        }
        // The kernel may have bound drivers to the new interfaces in the
        // meantime; claiming kicks them out again.
        self.claim_interfaces(&mut state);
        drop(state);

        result
    }

    /// Perform a SET_INTERFACE through the kernel. Blocks.
    pub fn set_interface(&self, interface: u8, alternate_setting: u8) -> io::Result<()> {
        let mut state = lock(&self.config);
        debug!("Setting interface {interface} to alternate setting {alternate_setting}");
        sys::set_interface(self.fd(), interface, alternate_setting)?;
        state
            .alternate_settings
            .insert(interface, alternate_setting);
        drop(state);
        Ok(())
    }

    /// Clear an endpoint halt on the device and reset the host side. Blocks.
    pub fn clear_halt(&self, endpoint_address: u8) -> io::Result<()> {
        debug!("Clearing halt of endpoint {endpoint_address:#x}");
        sys::clear_halt(self.fd(), endpoint_address)
    }

    /// Descriptor of an endpoint in the currently active alternate settings.
    pub fn endpoint_descriptor(&self, endpoint_address: u8) -> Option<EndpointDescriptor> {
        let state = lock(&self.config);
        let config = state
            .descriptors
            .configuration(state.active_configuration)?;
        state
            .alternate_settings
            .iter()
            .filter_map(|(&interface, &alt)| config.alternate_setting(interface, alt))
            .flat_map(|interface| interface.endpoints.iter())
            .find(|endpoint| endpoint.address == endpoint_address)
            .copied()
    }

    // ---------------------------------------------------------------------
    // URB handling
    // ---------------------------------------------------------------------

    pub fn submit(&self, request: UrbRequest) -> io::Result<SubmittedUrb> {
        let mut pending = lock(&self.pending);
        if pending.closed {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }

        let UrbRequest {
            kind,
            endpoint,
            mut buffer,
            iso_packet_lengths,
        } = request;
        let invalid = |_| io::Error::from_raw_os_error(libc::EINVAL);
        let buffer_length = i32::try_from(buffer.len()).map_err(invalid)?;
        let number_of_packets = i32::try_from(iso_packet_lengths.len()).map_err(invalid)?;

        let mut storage = UrbStorage::new(iso_packet_lengths.len());
        let urb = storage.urb();
        let iso_descriptors = storage.iso_descriptors();
        // SAFETY: The storage is zero-initialized, suitably aligned and large
        // enough for the Urb followed by `iso_packet_lengths.len()` descriptors.
        unsafe {
            (*urb).urb_type = kind.raw();
            (*urb).endpoint = endpoint;
            (*urb).flags = if kind == UrbKind::Isochronous {
                sys::URB_ISO_ASAP
            } else {
                0
            };
            (*urb).buffer = buffer.as_mut_ptr().cast();
            (*urb).buffer_length = buffer_length;
            (*urb).number_of_packets = number_of_packets;
            for (i, &length) in iso_packet_lengths.iter().enumerate() {
                (*iso_descriptors.add(i)).length = length;
            }
        }

        // SAFETY: The URB and the buffer are valid as set up above. Both are
        // heap allocations that are stored in `pending` (moving the owners
        // does not move the allocations) until the URB is reaped, or until
        // the device is dropped, which closes the file descriptor first.
        unsafe { sys::submit_urb(self.fd(), urb) }?;

        let id = UrbId(urb as usize);
        let (responder, completion) = oneshot::channel();
        pending.urbs.insert(
            id,
            PendingUrb {
                storage,
                buffer,
                responder: Some(responder),
            },
        );
        drop(pending);

        Ok(SubmittedUrb { id, completion })
    }

    /// Request cancellation of an URB. Its completion is still delivered.
    pub fn discard(&self, id: UrbId) {
        // Holding the lock guarantees that the URB was not reaped (and the
        // address reused) in the meantime.
        let mut pending = lock(&self.pending);
        if let Some(urb) = pending.urbs.get_mut(&id) {
            // EINVAL means the URB completed already and waits to be reaped.
            if let Err(err) = sys::discard_urb(self.fd(), urb.storage.urb()) {
                debug!("discarding URB failed: {err}");
            }
        }
    }

    fn connected(&self) -> bool {
        !matches!(
            sys::get_speed(self.fd()),
            Err(err) if err.raw_os_error() == Some(libc::ENODEV)
        )
    }

    fn map_status(&self, status: i32) -> UrbStatus {
        match -status {
            0 => UrbStatus::Completed,
            // Short packet with URB_SHORT_NOT_OK, which we never set.
            libc::EREMOTEIO => UrbStatus::Completed,
            libc::EPIPE => UrbStatus::Stall,
            libc::ENOENT | libc::ECONNRESET => UrbStatus::Cancelled,
            libc::ENODEV => UrbStatus::Disconnected,
            // URBs of a removed device fail with ESHUTDOWN (or a protocol
            // error if they were running). Tell them apart from real
            // transfer errors.
            errno if !self.connected() => {
                debug!("URB failed with errno {errno} on disconnected device");
                UrbStatus::Disconnected
            }
            errno => UrbStatus::Error(errno),
        }
    }

    fn complete(&self, urb: *mut Urb) {
        let mut pending = lock(&self.pending);
        let Some(mut entry) = pending.urbs.remove(&UrbId(urb as usize)) else {
            warn!("Reaped unknown URB {urb:p}");
            return;
        };
        drop(pending);

        let urb = entry.storage.urb();
        let iso_descriptors = entry.storage.iso_descriptors();
        // SAFETY: The URB was reaped, so the kernel is done with it. The
        // storage holds a valid Urb followed by `number_of_packets` descriptors.
        let (status, actual_length, iso) = unsafe {
            let packets = usize::try_from((*urb).number_of_packets).unwrap_or(0);
            let iso: Vec<IsoPacketDesc> = if (*urb).urb_type == sys::URB_TYPE_ISO {
                (0..packets).map(|i| *iso_descriptors.add(i)).collect()
            } else {
                vec![]
            };
            ((*urb).status, (*urb).actual_length, iso)
        };

        let completion = UrbCompletion {
            status: self.map_status(status),
            actual_length: usize::try_from(actual_length).unwrap_or(0),
            buffer: std::mem::take(&mut entry.buffer),
            iso_packets: iso
                .iter()
                .map(|desc| IsoPacketResult {
                    // The kernel stores a negative errno in an unsigned field.
                    status: self.map_status(desc.status as i32),
                    actual_length: desc.actual_length as usize,
                })
                .collect(),
        };

        if let Some(responder) = entry.responder.take() {
            // The submitter may have lost interest; that is fine.
            let _ = responder.send(completion);
        }
    }

    /// Reap all completed URBs. Only returns with an error: `WouldBlock`
    /// when there is nothing left to reap, `ENODEV` when the device is gone.
    fn reap_completed(&self) -> io::Result<()> {
        loop {
            let urb = sys::reap_urb_ndelay(self.fd())?;
            self.complete(urb);
        }
    }

    /// Deliver URB completions until the device disconnects or `cancel` fires.
    pub async fn run_reaper(&self, cancel: CancellationToken) {
        loop {
            let mut guard = select! {
                () = cancel.cancelled() => break,
                guard = self.fd.writable() => match guard {
                    Ok(guard) => guard,
                    Err(err) => {
                        warn!("Waiting for usbfs completions failed: {err}");
                        break;
                    }
                },
            };

            match guard.try_io(|_| self.reap_completed()) {
                // Nothing left to reap; readiness was cleared.
                Err(_would_block) => {}
                Ok(Err(err)) if err.raw_os_error() == Some(libc::ENODEV) => {
                    info!("USB device was disconnected");
                    break;
                }
                Ok(Err(err)) => {
                    warn!("Reaping URBs failed: {err}");
                    break;
                }
                Ok(Ok(())) => unreachable!("reap_completed only returns errors"),
            }
        }

        // Nobody will deliver completions anymore. Dropping the responders
        // tells all waiters that the device is gone. The URB memory itself
        // stays around until the file descriptor is closed.
        let mut pending = lock(&self.pending);
        pending.closed = true;
        for urb in pending.urbs.values_mut() {
            urb.responder = None;
        }
    }
}

/// Reset a USB device through its usbfs file descriptor.
pub fn reset(file: &File) -> io::Result<()> {
    sys::reset(file.as_fd())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_t_decoding() {
        // makedev(189, 1) and makedev(259, 70000)
        assert_eq!(major_minor(0xbd01), (189, 1));
        assert_eq!(major_minor(0x1111_0370), (259, 70000));
    }
}
