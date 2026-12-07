//! Raw bindings to the Linux usbfs interface (`linux/usbdevice_fs.h`).
//!
//! Only the small subset usbvfiod needs is bound here. All wrappers return
//! [`std::io::Result`] with the errno of the failed ioctl.

use std::{
    ffi::{c_int, c_uchar, c_uint, c_ulong, c_void},
    io,
    os::fd::{AsRawFd, BorrowedFd},
};

pub const URB_TYPE_ISO: c_uchar = 0;
pub const URB_TYPE_INTERRUPT: c_uchar = 1;
pub const URB_TYPE_CONTROL: c_uchar = 2;
pub const URB_TYPE_BULK: c_uchar = 3;

pub const URB_ISO_ASAP: c_uint = 0x02;

/// Values returned by `USBDEVFS_GET_SPEED` (`enum usb_device_speed`).
pub mod speed {
    pub const LOW: i32 = 1;
    pub const FULL: i32 = 2;
    pub const HIGH: i32 = 3;
    pub const WIRELESS: i32 = 4;
    pub const SUPER: i32 = 5;
    pub const SUPER_PLUS: i32 = 6;
}

/// `struct usbdevfs_iso_packet_desc`
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct IsoPacketDesc {
    pub length: c_uint,
    pub actual_length: c_uint,
    pub status: c_uint,
}

/// `struct usbdevfs_urb` without the trailing flexible `iso_frame_desc` array.
#[repr(C)]
#[derive(Debug)]
pub struct Urb {
    pub urb_type: c_uchar,
    pub endpoint: c_uchar,
    pub status: c_int,
    pub flags: c_uint,
    pub buffer: *mut c_void,
    pub buffer_length: c_int,
    pub actual_length: c_int,
    pub start_frame: c_int,
    /// Union with `stream_id` in the C definition; we only use streams never.
    pub number_of_packets: c_int,
    pub error_count: c_int,
    pub signr: c_uint,
    pub usercontext: *mut c_void,
}

/// `struct usbdevfs_setinterface`
#[repr(C)]
#[derive(Debug)]
struct SetInterface {
    interface: c_uint,
    altsetting: c_uint,
}

const MAX_DRIVER_NAME: usize = 255;

/// `struct usbdevfs_disconnect_claim`
#[repr(C)]
struct DisconnectClaim {
    interface: c_uint,
    flags: c_uint,
    driver: [u8; MAX_DRIVER_NAME + 1],
}

/// `struct usbdevfs_ctrltransfer`
#[repr(C)]
#[derive(Debug)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut c_void,
}

// ioctl number encoding of asm-generic/ioctl.h (used by x86 and arm64).
const IOC_NONE: c_ulong = 0;
const IOC_WRITE: c_ulong = 1;
const IOC_READ: c_ulong = 2;
const USBDEVFS_MAGIC: c_ulong = b'U' as c_ulong;

const fn ioc(dir: c_ulong, nr: c_ulong, size: usize) -> c_ulong {
    (dir << 30) | ((size as c_ulong) << 16) | (USBDEVFS_MAGIC << 8) | nr
}

const USBDEVFS_CONTROL: c_ulong = ioc(IOC_READ | IOC_WRITE, 0, size_of::<CtrlTransfer>());
const USBDEVFS_SETINTERFACE: c_ulong = ioc(IOC_READ, 4, size_of::<SetInterface>());
const USBDEVFS_SETCONFIGURATION: c_ulong = ioc(IOC_READ, 5, size_of::<c_uint>());
const USBDEVFS_SUBMITURB: c_ulong = ioc(IOC_READ, 10, size_of::<Urb>());
const USBDEVFS_DISCARDURB: c_ulong = ioc(IOC_NONE, 11, 0);
const USBDEVFS_REAPURBNDELAY: c_ulong = ioc(IOC_WRITE, 13, size_of::<*mut c_void>());
const USBDEVFS_RELEASEINTERFACE: c_ulong = ioc(IOC_READ, 16, size_of::<c_uint>());
const USBDEVFS_RESET: c_ulong = ioc(IOC_NONE, 20, 0);
const USBDEVFS_CLEAR_HALT: c_ulong = ioc(IOC_READ, 21, size_of::<c_uint>());
const USBDEVFS_DISCONNECT_CLAIM: c_ulong = ioc(IOC_READ, 27, size_of::<DisconnectClaim>());
const USBDEVFS_GET_SPEED: c_ulong = ioc(IOC_NONE, 31, 0);

fn check(ret: c_int) -> io::Result<c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Issue an ioctl whose argument is a pointer (or an integer passed as pointer).
///
/// # Safety
///
/// `arg` must be valid for whatever the kernel does with it for `request`.
unsafe fn ioctl_ptr(fd: BorrowedFd<'_>, request: c_ulong, arg: *mut c_void) -> io::Result<c_int> {
    // SAFETY: Forwarded to the caller.
    check(unsafe { libc::ioctl(fd.as_raw_fd(), request, arg) })
}

pub fn reset(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: USBDEVFS_RESET takes no argument.
    unsafe { ioctl_ptr(fd, USBDEVFS_RESET, std::ptr::null_mut()) }.map(|_| ())
}

pub fn get_speed(fd: BorrowedFd<'_>) -> io::Result<i32> {
    // SAFETY: USBDEVFS_GET_SPEED takes no argument and returns the speed.
    unsafe { ioctl_ptr(fd, USBDEVFS_GET_SPEED, std::ptr::null_mut()) }
}

pub fn set_configuration(fd: BorrowedFd<'_>, value: u8) -> io::Result<()> {
    let mut value = c_uint::from(value);
    // SAFETY: The kernel reads one unsigned int from the pointer, which is valid.
    unsafe { ioctl_ptr(fd, USBDEVFS_SETCONFIGURATION, (&raw mut value).cast()) }.map(|_| ())
}

pub fn set_interface(fd: BorrowedFd<'_>, interface: u8, altsetting: u8) -> io::Result<()> {
    let mut arg = SetInterface {
        interface: interface.into(),
        altsetting: altsetting.into(),
    };
    // SAFETY: The kernel reads a struct usbdevfs_setinterface, which is valid.
    unsafe { ioctl_ptr(fd, USBDEVFS_SETINTERFACE, (&raw mut arg).cast()) }.map(|_| ())
}

/// Claim an interface for usbfs, kicking out any kernel driver bound to it.
pub fn disconnect_claim(fd: BorrowedFd<'_>, interface: u8) -> io::Result<()> {
    let mut arg = DisconnectClaim {
        interface: interface.into(),
        flags: 0,
        driver: [0; MAX_DRIVER_NAME + 1],
    };
    // SAFETY: The kernel reads a struct usbdevfs_disconnect_claim, which is valid.
    unsafe { ioctl_ptr(fd, USBDEVFS_DISCONNECT_CLAIM, (&raw mut arg).cast()) }.map(|_| ())
}

pub fn release_interface(fd: BorrowedFd<'_>, interface: u8) -> io::Result<()> {
    let mut interface = c_uint::from(interface);
    // SAFETY: The kernel reads one unsigned int from the pointer, which is valid.
    unsafe { ioctl_ptr(fd, USBDEVFS_RELEASEINTERFACE, (&raw mut interface).cast()) }.map(|_| ())
}

/// Clear a halt condition on the device and reset the host side endpoint state.
pub fn clear_halt(fd: BorrowedFd<'_>, endpoint_address: u8) -> io::Result<()> {
    let mut endpoint = c_uint::from(endpoint_address);
    // SAFETY: The kernel reads one unsigned int from the pointer, which is valid.
    unsafe { ioctl_ptr(fd, USBDEVFS_CLEAR_HALT, (&raw mut endpoint).cast()) }.map(|_| ())
}

/// Synchronous control IN transfer. Only used during device setup.
pub fn control_in(
    fd: BorrowedFd<'_>,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    data: &mut [u8],
) -> io::Result<usize> {
    let mut arg = CtrlTransfer {
        request_type,
        request,
        value,
        index,
        length: u16::try_from(data.len()).unwrap_or(u16::MAX),
        timeout: 1000,
        data: data.as_mut_ptr().cast(),
    };
    // SAFETY: The kernel writes at most `length` bytes to `data`, which is valid
    // for at least as many bytes.
    unsafe { ioctl_ptr(fd, USBDEVFS_CONTROL, (&raw mut arg).cast()) }
        .map(|len| usize::try_from(len).unwrap_or(0))
}

/// Submit an URB.
///
/// # Safety
///
/// `urb` must point to a valid URB (including `number_of_packets` iso
/// descriptors behind it for iso URBs) whose buffer is valid for
/// `buffer_length` bytes. The URB and its buffer must stay valid and must not
/// move until the URB was reaped or the file descriptor was closed.
pub unsafe fn submit_urb(fd: BorrowedFd<'_>, urb: *mut Urb) -> io::Result<()> {
    // SAFETY: Forwarded to the caller.
    unsafe { ioctl_ptr(fd, USBDEVFS_SUBMITURB, urb.cast()) }.map(|_| ())
}

/// Ask the kernel to cancel a submitted URB. The URB still has to be reaped.
pub fn discard_urb(fd: BorrowedFd<'_>, urb: *mut Urb) -> io::Result<()> {
    // SAFETY: The kernel only uses the pointer value to look up a pending URB;
    // it does not dereference it.
    unsafe { ioctl_ptr(fd, USBDEVFS_DISCARDURB, urb.cast()) }.map(|_| ())
}

/// Reap a completed URB without blocking. Returns `WouldBlock` if none is ready.
pub fn reap_urb_ndelay(fd: BorrowedFd<'_>) -> io::Result<*mut Urb> {
    let mut urb: *mut Urb = std::ptr::null_mut();
    // SAFETY: The kernel writes one pointer to the provided location, which is
    // valid. It also writes back the URB's status fields to the URB itself,
    // which the submitter guarantees to still be valid.
    unsafe { ioctl_ptr(fd, USBDEVFS_REAPURBNDELAY, (&raw mut urb).cast()) }?;
    Ok(urb)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Reference values computed from the C headers on x86_64.
    #[test]
    fn ioctl_numbers() {
        assert_eq!(USBDEVFS_CONTROL, 0xc018_5500);
        assert_eq!(USBDEVFS_SUBMITURB, 0x8038_550a);
        assert_eq!(USBDEVFS_DISCARDURB, 0x0000_550b);
        assert_eq!(USBDEVFS_REAPURBNDELAY, 0x4008_550d);
        assert_eq!(USBDEVFS_SETINTERFACE, 0x8008_5504);
        assert_eq!(USBDEVFS_SETCONFIGURATION, 0x8004_5505);
        assert_eq!(USBDEVFS_RELEASEINTERFACE, 0x8004_5510);
        assert_eq!(USBDEVFS_RESET, 0x0000_5514);
        assert_eq!(USBDEVFS_CLEAR_HALT, 0x8004_5515);
        assert_eq!(USBDEVFS_DISCONNECT_CLAIM, 0x8108_551b);
        assert_eq!(USBDEVFS_GET_SPEED, 0x0000_551f);
    }

    #[test]
    fn struct_layout() {
        assert_eq!(size_of::<Urb>(), 56);
        assert_eq!(size_of::<IsoPacketDesc>(), 12);
        assert_eq!(size_of::<CtrlTransfer>(), 24);
    }
}
