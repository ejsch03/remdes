## Needs you

- [ ] Control the desktop from the laptop: hand over the mouse and keyboard with Ctrl+Alt+Shift+Z, and unlock the lock screen from there. (Tick it if you did when the laptop joined as admin on 2026-12-05.)
- [ ] Run the VA-API test on the desktop's Intel UHD 770 (`ls -l /dev/dri/by-path` shows its render node: pci-0000:00:02.0, renderD128 since the boot of 2026-11-30, where renderD129 is the NVIDIA GPU):
  `REMDES_TEST_GPU=/dev/dri/renderD128 cargo test -p server --release -- --ignored --nocapture vaapi`
  It compares the pictures with FFmpeg's own encoder on that GPU, which tells whether the old 19.6 dB was a fault.
- [ ] Make the desktop reachable from outside: turn on UPnP or NAT-PMP in the TP-Link router's app and run `server --open-port`, or have the router reserve the desktop an address and forward UDP 54287 to it by hand (the desktop's address keeps changing: 192.168.0.117, then .120, now .121, while the router's rule still points at .117). Also delete the old firewall rule: `sudo ufw delete allow 54277/tcp`.

## Next

Nothing: what's left needs you, or is for later.

## Later

- [ ] VA-API on AMD GPUs and Intel's newer ones. It works on the laptop's Comet Lake; the UHD 770 waits on the test above.
- Games (they go through Sunshine and Moonlight for now):
  - [ ] Try the PS5 controller in a real game from the laptop.
  - [ ] Try Game mode's mouselook in a real game.
  - [ ] AV1, once a sharer's GPU can encode it.
