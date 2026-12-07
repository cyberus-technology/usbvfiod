//! Minimal parser for the descriptor blob that usbfs returns on `read()`.
//!
//! The blob consists of the device descriptor followed by the full
//! configuration descriptors (`wTotalLength` bytes each) of all
//! configurations, as cached by the kernel.

const DESCRIPTOR_TYPE_CONFIGURATION: u8 = 0x02;
const DESCRIPTOR_TYPE_INTERFACE: u8 = 0x04;
const DESCRIPTOR_TYPE_ENDPOINT: u8 = 0x05;
const DEVICE_DESCRIPTOR_LENGTH: usize = 18;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointDescriptor {
    pub address: u8,
    pub attributes: u8,
    /// Raw `wMaxPacketSize`, including the high-bandwidth bits for USB 2.
    pub max_packet_size: u16,
}

impl EndpointDescriptor {
    /// Size of a single packet in bytes.
    pub const fn packet_size(&self) -> usize {
        (self.max_packet_size & 0x7ff) as usize
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceDescriptor {
    pub number: u8,
    pub alternate_setting: u8,
    pub endpoints: Vec<EndpointDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigurationDescriptor {
    pub value: u8,
    /// All alternate settings of all interfaces.
    pub interfaces: Vec<InterfaceDescriptor>,
}

impl ConfigurationDescriptor {
    /// The distinct interface numbers of this configuration.
    pub fn interface_numbers(&self) -> Vec<u8> {
        let mut numbers: Vec<u8> = self.interfaces.iter().map(|i| i.number).collect();
        numbers.sort_unstable();
        numbers.dedup();
        numbers
    }

    pub fn alternate_setting(
        &self,
        interface: u8,
        alternate_setting: u8,
    ) -> Option<&InterfaceDescriptor> {
        self.interfaces
            .iter()
            .find(|i| i.number == interface && i.alternate_setting == alternate_setting)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceDescriptors {
    pub configurations: Vec<ConfigurationDescriptor>,
}

impl DeviceDescriptors {
    pub fn parse(blob: &[u8]) -> Self {
        let mut configurations = vec![];
        let mut rest = blob.get(DEVICE_DESCRIPTOR_LENGTH..).unwrap_or_default();

        while rest.len() >= 4 {
            let total_length = usize::from(u16::from_le_bytes([rest[2], rest[3]]));
            if rest[1] != DESCRIPTOR_TYPE_CONFIGURATION || total_length < 4 {
                break;
            }
            let (config, next) = rest.split_at(total_length.min(rest.len()));
            configurations.push(parse_configuration(config));
            rest = next;
        }

        Self { configurations }
    }

    pub fn configuration(&self, value: u8) -> Option<&ConfigurationDescriptor> {
        self.configurations.iter().find(|c| c.value == value)
    }
}

fn parse_configuration(config: &[u8]) -> ConfigurationDescriptor {
    let value = config.get(5).copied().unwrap_or(0);
    let mut interfaces: Vec<InterfaceDescriptor> = vec![];

    let mut rest = config;
    while rest.len() >= 2 {
        let length = usize::from(rest[0]);
        if length < 2 || length > rest.len() {
            break;
        }
        let (descriptor, next) = rest.split_at(length);
        match descriptor[1] {
            DESCRIPTOR_TYPE_INTERFACE if length >= 4 => interfaces.push(InterfaceDescriptor {
                number: descriptor[2],
                alternate_setting: descriptor[3],
                endpoints: vec![],
            }),
            DESCRIPTOR_TYPE_ENDPOINT if length >= 6 => {
                if let Some(interface) = interfaces.last_mut() {
                    interface.endpoints.push(EndpointDescriptor {
                        address: descriptor[2],
                        attributes: descriptor[3],
                        max_packet_size: u16::from_le_bytes([descriptor[4], descriptor[5]]),
                    });
                }
            }
            _ => {}
        }
        rest = next;
    }

    ConfigurationDescriptor { value, interfaces }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_two_configurations() {
        let mut blob = vec![0u8; DEVICE_DESCRIPTOR_LENGTH];
        // configuration 1: interface 0 alt 0 with ep 0x81, interface 0 alt 1 with ep 0x81 (bigger)
        let config1: &[u8] = &[
            9, 2, 41, 0, 1, 1, 0, 0x80, 50, // config
            9, 4, 0, 0, 1, 0xff, 0, 0, 0, // interface 0 alt 0
            7, 5, 0x81, 1, 0, 0, 1, // iso ep, maxp 0
            9, 4, 0, 1, 1, 0xff, 0, 0, 0, // interface 0 alt 1
            7, 5, 0x81, 1, 0x00, 0x14, 1, // iso ep, maxp 0x1400
        ];
        // configuration 2: interface 0 with bulk out 0x02, interface 1 without endpoints
        let config2: &[u8] = &[
            9, 2, 34, 0, 2, 2, 0, 0x80, 50, // config
            9, 4, 0, 0, 1, 0xff, 0, 0, 0, // interface 0
            5, 0x24, 0, 0, 0, // class specific junk
            7, 5, 0x02, 2, 0, 2, 0, // bulk ep, maxp 512
            4, 0x30, 0, 0, // too short to be anything sensible, skipped
        ];
        blob.extend_from_slice(config1);
        blob.extend_from_slice(config2);

        let descriptors = DeviceDescriptors::parse(&blob);
        assert_eq!(descriptors.configurations.len(), 2);

        let c1 = descriptors.configuration(1).unwrap();
        assert_eq!(c1.interface_numbers(), vec![0]);
        let alt1 = c1.alternate_setting(0, 1).unwrap();
        assert_eq!(alt1.endpoints[0].address, 0x81);
        assert_eq!(alt1.endpoints[0].max_packet_size, 0x1400);
        assert_eq!(alt1.endpoints[0].packet_size(), 0x400);

        let c2 = descriptors.configuration(2).unwrap();
        assert_eq!(c2.interfaces.len(), 1);
        assert_eq!(c2.interfaces[0].endpoints[0].packet_size(), 512);
    }

    #[test]
    fn parse_garbage_does_not_panic() {
        assert!(DeviceDescriptors::parse(&[]).configurations.is_empty());
        let mut blob = vec![0u8; DEVICE_DESCRIPTOR_LENGTH];
        blob.extend_from_slice(&[9, 2, 0xff, 0xff, 0, 1, 0, 0, 0, 0, 1]);
        let descriptors = DeviceDescriptors::parse(&blob);
        assert_eq!(descriptors.configurations.len(), 1);
    }
}
