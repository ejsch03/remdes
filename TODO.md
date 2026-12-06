## Needs you

- [ ] Control the desktop from the laptop: hand over the mouse and keyboard with Ctrl+Alt+Shift+Z, and unlock the lock screen from there. (Tick it if you did when the laptop joined as admin on 2026-12-05.)
- [ ] Run the VA-API test on the desktop's Intel UHD 770 (`ls -l /dev/dri/by-path` shows its render node):
  `REMDES_TEST_GPU=/dev/dri/renderD129 cargo test -p server --release -- --ignored --nocapture vaapi`
  It compares the pictures with FFmpeg's own encoder on that GPU, which tells whether the old 19.6 dB was a fault.
- [ ] Keep the desktop's GPU clocks up while sharing: `sudo nvidia-smi --lock-gpu-clocks=1500,2100` (`sudo nvidia-smi --reset-gpu-clocks` undoes it). At idle clocks a 1440p frame takes 10–12 ms to encode instead of about 2.4. If the server's "encode ... ms avg" stays near 3 ms, add it to the README.
- [ ] Make the desktop reachable from outside: turn on UPnP or NAT-PMP in the TP-Link router's app and run `server --open-port`, or forward UDP 54287 to 192.168.0.120 by hand. Also delete the old firewall rule: `sudo ufw delete allow 54277/tcp`.

## Next

Nothing: what's left needs you, or is for later.

## Later

- [ ] VA-API on AMD GPUs and Intel's newer ones. It works on the laptop's Comet Lake; the UHD 770 waits on the test above.
- Games (they go through Sunshine and Moonlight for now):
  - [ ] Find out whether a high GPU priority helps beside a game that keeps the GPU busy (`sudo setcap cap_sys_nice+ep` on a test copy of the server).
  - [ ] Try the PS5 controller in a real game from the laptop.
  - [ ] Try Game mode's mouselook in a real game.
  - [ ] AV1, once a sharer's GPU can encode it.
