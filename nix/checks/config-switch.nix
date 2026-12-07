{
  testutils,
}:
let
  iface = testutils.usbNetInterface;
  gateway = testutils.usbNetGatewayIp;
  guestIp = testutils.usbNetGuestIp;

  # QEMU's usb-net offers two configurations: 1 is CDC Ethernet, 2 is RNDIS.
  # Linux picks the CDC Ethernet configuration by default. Switching between
  # them from within the guest exercises SET_CONFIGURATION pass-through,
  # including releasing and re-claiming the interfaces on the host.
  testScript = ''
    def find_device():
      return cloud_hypervisor.succeed(
        "dirname $(grep -lx a4a2 /sys/bus/usb/devices/*/idProduct)",
        timeout=ONE_MINUTE).strip()

    def check_network(expected_driver, configuration):
      cloud_hypervisor.wait_until_succeeds(f"grep -qx {configuration} {device}/bConfigurationValue", timeout=ONE_MINUTE)
      cloud_hypervisor.wait_until_succeeds("test -e /sys/class/net/${iface}", timeout=TWO_MINUTES)
      out = cloud_hypervisor.succeed("readlink /sys/class/net/${iface}/device/driver", timeout=ONE_MINUTE)
      t.assertIn(expected_driver, out)
      cloud_hypervisor.succeed("ip addr replace ${guestIp}/24 dev ${iface}", timeout=ONE_MINUTE)
      cloud_hypervisor.succeed("ip link set ${iface} up", timeout=ONE_MINUTE)
      cloud_hypervisor.wait_until_succeeds("grep -q 1 /sys/class/net/${iface}/carrier", timeout=ONE_MINUTE)
      # Large pings span multiple packets in both directions.
      cloud_hypervisor.wait_until_succeeds("ping -I ${iface} -c 1 -W 2 ${gateway}", timeout=ONE_MINUTE)
      cloud_hypervisor.succeed("ping -I ${iface} -c 5 -s 1400 ${gateway}", timeout=ONE_MINUTE)

    def switch_configuration(configuration):
      cloud_hypervisor.succeed(f"echo {configuration} > {device}/bConfigurationValue", timeout=ONE_MINUTE)

    cloud_hypervisor.wait_until_succeeds("lsusb -d 0525:a4a2", timeout=TWO_MINUTES)
    device = find_device()
    print(f"usb-net device is {device}")

    check_network("cdc_ether", 1)

    switch_configuration(2)
    check_network("rndis_host", 2)

    # Unconfigure in between, and go back to CDC Ethernet.
    switch_configuration(0)
    cloud_hypervisor.wait_until_succeeds("! test -e /sys/class/net/${iface}", timeout=ONE_MINUTE)
    switch_configuration(1)
    check_network("cdc_ether", 1)

    # Setting the active configuration again resets the device's interfaces.
    switch_configuration(1)
    check_network("cdc_ether", 1)

    # The host saw all the switches.
    machine.succeed("journalctl -u usbvfiod | grep -q 'Switching configuration from 2 to 0'")
  '';
in
{
  config-switch = testutils.mkUsbTest {
    name = "config-switch";
    virtualDevices = [
      {
        type = "net";
        usbVersion = "3";
        udevRule.symlink = "netdevice";
      }
    ];
    inherit testScript;
  };
}
