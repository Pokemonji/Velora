# Controller hotplug checklist

Use one physical gamepad connected to Android. Before streaming, open
`joy.cpl` on Windows and note the existing controller count. Use the virtual
controller’s **Properties** → **Test** view to watch buttons and axes.

- [ ] **Connect first.** Confirm Android recognizes the pad. Enable **Forward
  controller** on Android and **Allow virtual Xbox 360 controller** on the
  host. [Start a stream](../README.md#pair-and-stream). Expect one additional
  Xbox 360 device. Press and release a button and move a stick to establish
  the normal response and resting position.
- [ ] **Disconnect while holding.** Hold the button until Windows shows it
  pressed. Unplug the USB cable or power off the Bluetooth pad without
  releasing the button. Leave the stream running. The virtual device should
  stay present with no stuck buttons or movement.
- [ ] **Reconnect.** Release the button and reconnect the same pad to Android.
  Check that the count is still baseline plus one. Press and release again.
  Only the original virtual pad should respond, with no duplicate device.
- [ ] **End the session.** Stop the stream while holding a button. Release it
  and refresh the Windows controller list. Expect the original count and no
  lingering input.

Repeat for each streaming transport you test. Record the gamepad model and
USB or Bluetooth connection under Device, both OS versions under OS, and TCP
or UDP under Transport. Use one row per check. Leave untested results blank.

| Device | OS | Transport | Check | Expected | Observed |
| --- | --- | --- | --- | --- | --- |
| | | | | | |
| | | | | | |
| | | | | | |
| | | | | | |
