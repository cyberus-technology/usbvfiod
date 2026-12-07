{
  testutils,
}:
let
  # QEMU's usb-audio is a full-speed device with an isochronous OUT endpoint
  # for playback. QEMU records everything it receives into a wav file, so we
  # can check that the audio data made it through usbvfiod unmodified.
  mkTestScript = wavPath: ''
    rate = 48000
    frame_size = 4 # S16_LE, stereo
    seconds = 3
    size = rate * frame_size * seconds
    chunk_size = 4096

    def guest_chunk(offset):
      out = cloud_hypervisor.succeed(
        f"od -An -tx1 -v -j {offset} -N {chunk_size} /tmp/noise.raw | tr -dc 0-9a-f",
        timeout=ONE_MINUTE)
      return bytes.fromhex(out)

    def recorded():
      with open("${wavPath}", "rb") as f:
        return f.read()

    def play_and_check(run):
      before = len(recorded())
      cloud_hypervisor.succeed(f"head -c {size} /dev/urandom > /tmp/noise.raw", timeout=ONE_MINUTE)
      cloud_hypervisor.succeed(
        "aplay -D hw:0,0 -t raw -f S16_LE -r 48000 -c 2 /tmp/noise.raw",
        timeout=ONE_MINUTE)
      # QEMU plays (and records) in real time; wait for the tail end.
      machine.sleep(2)
      data = recorded()[before:]
      print(f"run {run}: QEMU recorded {len(data)} bytes, {size} bytes were played")
      # Playback timing may add or drop a little at the edges, but the
      # bulk of the noise has to arrive bit-exact and in order.
      t.assertGreater(len(data), size * 0.9)
      offsets = [size * i // 8 for i in range(1, 8)]
      positions = []
      for offset in offsets:
        position = data.find(guest_chunk(offset))
        t.assertNotEqual(position, -1, f"chunk at offset {offset} was not recorded")
        positions.append(position)
      t.assertEqual(positions, sorted(positions))
      # The distances between the chunks match the played data.
      for (o1, p1), (o2, p2) in zip(zip(offsets, positions), zip(offsets[1:], positions[1:])):
        t.assertEqual(p2 - p1, o2 - o1)

    cloud_hypervisor.wait_until_succeeds("aplay -l | grep -q card", timeout=TWO_MINUTES)
    print(cloud_hypervisor.succeed("aplay -l", timeout=ONE_MINUTE))
    # Play at full volume, so QEMU does not scale the samples.
    print(cloud_hypervisor.succeed("amixer -c 0 sset \"Audio Output Volume Control\" 100% unmute", timeout=ONE_MINUTE))

    # Play twice: stopping and restarting the stream switches the alternate
    # setting of the streaming interface and stops the endpoint in between.
    play_and_check(1)
    play_and_check(2)

    machine.succeed("journalctl -u usbvfiod | grep -q 'endpoint type IsochOut'")
  '';
in
builtins.listToAttrs (
  builtins.map
    (
      usbVersion:
      let
        name = "isochronous-usb-${builtins.replaceStrings [ "." ] [ "_" ] usbVersion}";
        device = {
          type = "audio";
          inherit usbVersion;
          udevRule.symlink = "audiodevice";
        };
      in
      {
        inherit name;
        value = testutils.mkUsbTest {
          inherit name;
          virtualDevices = [ device ];
          testScript = mkTestScript (testutils.mkAudioWavPath name device);
        };
      }
    )
    # QEMU's usb-audio is full-speed only and cannot attach to the EHCI controller.
    (builtins.filter (usbVersion: usbVersion != "2") (builtins.attrNames testutils.usbVersions))
)
