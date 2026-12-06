# OPi-CP2AA — Project Handoff / Status

> **Full Structured Handoff Package (`d:\Works\carplay\handoff\`):**
>
> - [`handoff/README.md`](./handoff/README.md) — Architecture, workspace map, guardrails, Docker build/OTA/read-only SD extraction commands
> - [`handoff/01-HARDWARE-AND-PROTOCOL-FACTS.md`](./handoff/01-HARDWARE-AND-PROTOCOL-FACTS.md) — Complete byte-level profile of Orange Pi Zero 2 (`H616`), 2019 MG3 (`Desay SV AS22`, `0424:4501`, `0789:0104`, MFi 2.0C, `AirPlay 210.81` full `/info`), and `OPPO Find N6`
> - [`handoff/02-EXPERIMENTS-AND-TIMING-MATRIX.md`](./handoff/02-EXPERIMENTS-AND-TIMING-MATRIX.md) — Complete 53-boot matrix (`v0.3.2`–`v0.5.2`) & 8 hypotheses definitively refuted by hardware logs
> - [`handoff/03-NEXT-ROOT-CAUSE-LEADS.md`](./handoff/03-NEXT-ROOT-CAUSE-LEADS.md) — Ranked next leads (ungated iAP2 `0x4E0E` `usbTransportIdentifier` matching `05ac:12a8` USB serial; isolated 5V power + `usbmon` on `bus 1`)

## Active continuation: OPi-CP2AA v0.8.12 — Call/Discord HFP & SCO Fix, YouTube Scrub A/V Sync, and Wireless AA/BT Coex Hardening (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-12-06)

### User issues investigated (`v0.8.11` & `v0.8.10` real-car logs)
1. **Phone calls & Discord still unusable (no RX/TX voice through car speakers/mic)**:
   - Linux `6.12` BlueZ SCO socket rejected `setsockopt(listen_fd, SOL_BLUETOOTH, BT_VOICE)` before `bind()` (`os error 77 / EBADFD`) and on already-connected `conn_fd` (`os error 22 / EINVAL`). Moved `BT_VOICE` `setsockopt` after `bind()` / before `listen()`, removed invalid post-accept `setsockopt`.
   - `HfpHfClient` concatenated `AT+VGS=15\rAT+VGM=15\r` in one write without waiting for `OK` and never sent `AT+NREC=0\r`; switched to sequential SLC stages (`AT+VGS=15\r` -> `OK` -> `AT+VGM=15\r` -> `OK` -> `AT+NREC=0\r`) plus AT event logging.
   - Real-car `v0.8.11` UWE5622 SCO capture showed non-zero SCO RX (`377/778` packets, peak `32767`) with suspected byte-order (`S16BE` vs `S16LE`) mismatch; added `ScoEndianDetector` with RX/TX byte-swapping in `crates/aa-sink/src/bt_wireless.rs`, added `call_active` media suppression in `crates/carplay-target/src/audio.rs` (`AudioRing::pop_mixed_48k_pair` / `pull_pcm_s16be`), and added telephony X-ray telemetry in `crates/carplay-target/src/airplay/client.rs` (`/info audioLatencies`, full `audio_entry` when `mic_mode.is_some()`, MIC RTP `hdr_hex`/`ts_delta`, and `tx_be_peak`).
2. **YouTube A/V desync after timeline scrubbing**:
   - Fast input `-ss` before `-i` with `-c:v copy` snapped FLV video to a prior keyframe while raw `s16le` PCM started at exact `seek_ms`, and dual-input DASH lacked `-copyts`; added `-noaccurate_seek` before `-ss`, `-copyts` for dual-input zero-copy seek, `-avoid_negative_ts make_zero` for non-copyts VOD, `-af aresample=async=1[:first_pts=0]`, `read_flv_stream(..., use_copyts)`, and continuous `audio_consumed_bytes` / `audio_origin_ms` tracking + `AudioRing::clear()` on rebuffer in `crates/cp2aa-daemon/src/youtube.rs`.
3. **Occasional Wireless AA disconnects during calls / BT coex**:
   - Real-car `v0.8.10` logs hit `Connection timed out (os error 110)` during UWE5622 Wi-Fi + BT SCO traffic spikes and post-call BT ACL reconnects re-sending AA RFCOMM `WifiStartRequest`; relaxed `WIRELESS_AA_STALE_RX_TIMEOUT` (`20s -> 25s`), write timeout (`3s -> 8s`), keepalive (`keepidle=8, keepintvl=3, keepcnt=4`), and `TCP_USER_TIMEOUT` (`15_000 ms`) in `crates/aa-sink/src/runner.rs`, added `last_aa_rx_ms` + `BT_RFCOMM_HEALTHY_TCP_GUARD_MS` (`8_000 ms`) so AA RFCOMM parks passively while TCP AA is healthy, and bounded `!aa_active` BT reconnect retry deadline to `<= 1s` in `crates/aa-sink/src/bt_wireless.rs`.

### Verification & Release Artifacts (`v0.8.12`)
- `cargo fmt --all -- --check`: passed (`0` diffs) in `opi-cp2aa-cross:v087-gcc`.
- `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
- `cargo test --workspace`: **258 passed; 0 failed** (`aa_sink` 50, `bridge_core` 13, `carplay_target` 129, `cp2aa_daemon` lib 64 + bin 2).
- `qemu-aarch64-static -L "$MNT_R" "$MNT_R/usr/local/bin/cp2aa-daemon" --version`: `cp2aa-daemon 0.8.12` (highest symbol `GLIBC_2.35`).
- `scripts/verify-rom.sh dist/OPi-CP2AA-v0.8.12-orangepizero2.img . 0.8.12`: **PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files**.
- Artifacts (rootfs/kernel/firmware unchanged from `v0.8.11`, so Web UI OTA of `cp2aa-daemon-v0.8.12` suffices):
  - `dist/cp2aa-daemon-v0.8.12` (`7,810,144` bytes, SHA-256 `be6242f6ebfd36b57f9f1b3713d3853597b77550ee3b98156ca2dd6faad7abf9`)
  - `dist/cp2aa-ctl-v0.8.12` (`723,408` bytes, SHA-256 `4d93e29402aee26f88db460880ae94fd9de924c8dc70464cf587ea4b3bd0d8b9`)
  - `dist/OPi-CP2AA-v0.8.12-orangepizero2.img` (`3,221,225,472` bytes, SHA-256 `9a890b7b29db03af97bbace5841f2df9cddf32f5a84570336a98ed064508e0f8`)
  - `dist/OPi-CP2AA-v0.8.12-orangepizero2.img.xz` (`565,756,156` bytes, SHA-256 `31a5a41d3b2b808957622f159072404dfe5e14e09a54a1e3f8409b7e47e63250`, `xz -t` & `sha256sum -c` OK)

## Active continuation: OPi-CP2AA v0.8.11 — Bidirectional Same-Port CarPlay `telephony` `20 ms` RTP, HFP `AT+BRSF=48` / `AT+VGS=15` / `AT+VGM=15` Gain & Call PCM Telemetry (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-12-01)

- **Branches:** `main` (`v0.8.11`; prior `v0.8.10` `d8b884f`, `v0.8.9` `775892f`, `v0.8.8`, `v0.8.7` `2d2f249`, `v0.8.6` `13ddd37`, `v0.8.5` `b6ea0ab`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Verification Gates (`opi-cp2aa-cross:v087-gcc`, `debian:bookworm-slim` + native `gcc-aarch64-linux-gnu` / `g++-aarch64-linux-gnu` Bookworm glibc 2.36 + `rustc 1.85.1`):**
  - `cargo fmt --all -- --check`: passed (`0` diffs).
  - `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `254 passed; 0 failed`** (`aa_sink` `48`, `bridge_core` `13`, `carplay_target` `128`, `cp2aa_daemon` lib `63` + bin `2`).
- **ARM64 ELFs & `v0.8.11` ROM (`dist/`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.11`: `7,810,072` B, SHA-256 `3eec4ca1d9d64f6ed7d1f4da69670e7d88189c485c1d2b1613d28e7edbf6a4f7` (`AArch64`, QEMU `cp2aa-daemon 0.8.11`; highest dynamic symbol `GLIBC_2.35`).
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.11`: `723,408` B, SHA-256 `416a592c70fc62a86ff9e8b88cca8d685f49448733a2624b33cd72ca04f9d2bb` (`AArch64`, highest dynamic symbol `GLIBC_2.34`).
  - `dist/OPi-CP2AA-v0.8.11-orangepizero2.img` (patched from `v0.8.10`, inherits rootfs `g_sys_sco_transmit_mode = 1` and `cp2aa-cpufreq.service`): `3,221,225,472` B, SHA-256 `10b09ace87ffc955337586d86468f3878762b2e005c51f073f0065bb1e5d65a6`.
  - `dist/OPi-CP2AA-v0.8.11-orangepizero2.img.xz`: `515,013,564` B, SHA-256 `5b72ce7ad578017fbe7c750a75d1ce42863e860b29dfbbab3e6cc7df746c533a` (`OPi-CP2AA-v0.8.11-orangepizero2.img.xz.sha256` written, `xz -t` OK, `sha256sum -c` OK).
  - `scripts/verify-rom.sh /mnt/d/Works/carplay/dist/OPi-CP2AA-v0.8.11-orangepizero2.img /mnt/d/Works/carplay 0.8.11`: **`PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`** (`deno 2.9.8`, `yt-dlp 2026.10.26`, `/` `1021M` avail `63%`).
- **Fixes & Diagnostics Implemented in `v0.8.11` (`v0.8.10` SD-Card Forensics: 2019 MG3 Desay SV `AS22` + OPPO Find N6):**
  - *Confirmed from `v0.8.10` logs:* `g_sys_sco_transmit_mode = 1` fixed UWE5622 SCO RX (`1,031`–`2,497` `120 B` RX packets vs `0` in `v0.8.9`), NightMode followed MG3 headlights (`sent=true`), and CPU freq ran at `936 MHz`.
  1. **Bidirectional Same-Port CarPlay `telephony` UDP Socket (`airplay/client.rs`):** `open_main_audio_stream` previously bound separate `rtp_sock` and `mic_sock` sockets when `mic_mode` was `Some(...)`, advertising `mic_sock` as `dataPort` in `SETUP /` while transmitting speaker RTP from `rtp_sock` on an unmatched port; cloned `rtp_sock` via `try_clone()` so TX and RX share the exact advertised `dataPort` UDP socket.
  2. **`20 ms` Voice RTP Framing & Dynamic PT Mirroring (`airplay/client.rs`):** Added `audio_frames_per_packet(rate, input)` (`320` samples / `640 B` for `16 kHz` `telephony`, `480` / `960 B` for `24 kHz` `speechRecognition`, keeping `media` at `352` samples / `PT=100` unchanged), `build_audio_rtp_packet_with_pt`, dynamic payload-type mirroring (`96..=127`) from MG3's incoming MIC RTP header, and `pcm_s16_endian_stats` / `hex_preview` logging on first + every 250th MIC RTP packet.
  3. **HFP HF Gain Commands & SCO PCM Telemetry (`bt_wireless.rs`):** Updated `HfpHfClient::initial_command()` to `AT+BRSF=48\r` (Remote Volume Control + Enhanced Call Status, matching SDP `Features = 0x0010`), appended `AT+VGS=15\rAT+VGM=15\r` upon HFP SLC completion, added `tracing::info!` logging for `+BRSF:`, `+BCS:`, `+VGS:`, `+VGM:`, `+BSIR:`, `+CIEV:`, and `ERROR`/`+CME ERROR`, and added `BT_VOICE` `setsockopt`/`getsockopt` checks plus `pcm_s16le_peak` nonzero/peak counts & hex preview in `run_sco_audio_bridge`.

---

## Active continuation: OPi-CP2AA v0.8.10 — Latched Early Headlight NightMode, CPU Floor & Multi-Frame Smoothness, and UWE5622 SCO-over-HCI Discord Mic/Speaker Fix (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-27)

- **Branches:** `main` (`v0.8.10`; prior `v0.8.9` `775892f`, `v0.8.8`, `v0.8.7` `2d2f249`, `v0.8.6` `13ddd37`, `v0.8.5` `b6ea0ab`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Verification Gates (`opi-cp2aa-cross:v087-gcc`, `debian:bookworm-slim` + native `gcc-aarch64-linux-gnu` / `g++-aarch64-linux-gnu` Bookworm glibc 2.36 + `rustc 1.85.1`):**
  - `cargo fmt --all -- --check`: passed (`0` diffs).
  - `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `250 passed; 0 failed`** (`aa_sink` `47`, `bridge_core` `13`, `carplay_target` `125`, `cp2aa_daemon` lib `63` + bin `2`).
- **ARM64 ELFs & `v0.8.10` ROM (`dist/`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.10`: `7,809,928` B, SHA-256 `1edd11e40eda0838bfadad87c818f49eefddc95638a76250af5d88d6a4ca56ec` (`AArch64`, QEMU `cp2aa-daemon 0.8.10`; highest dynamic symbol `GLIBC_2.35`).
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.10`: `723,408` B, SHA-256 `1fdb2c94a628167526ae40799689d4de8d727611c9ca1b10d11d202507947b0f` (`AArch64`, highest dynamic symbol `GLIBC_2.34`).
  - `dist/OPi-CP2AA-v0.8.10-orangepizero2.img` (patched from `v0.8.9`): `3,221,225,472` B, SHA-256 `0edc652c0067f7e6f9c50e2d7bc7753f01db913c5729a15a6af1b3df7f6e48b0`.
  - `dist/OPi-CP2AA-v0.8.10-orangepizero2.img.xz`: `515,010,592` B, SHA-256 `3325cd38d935a760537cac50ccded144c3c9179163e084f1a50b7b90f405a501` (`OPi-CP2AA-v0.8.10-orangepizero2.img.xz.sha256` written, `xz -t` OK, `sha256sum -c` OK).
  - `scripts/verify-rom.sh /mnt/d/Works/carplay/dist/OPi-CP2AA-v0.8.10-orangepizero2.img /mnt/d/Works/carplay 0.8.10`: **`PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`** (`deno 2.9.8`, `yt-dlp 2026.10.26`, `/` `1021M` avail `63%`).
- **3 Real-Car Fixes Implemented in `v0.8.10` (`v0.8.9` SD-Card Forensics: 2019 MG3 Desay SV `AS22` + OPPO Find N6):**
  1. **Latched CarPlay -> AA Headlight NightMode (`runner.rs`, `session.rs`, `airplay/client.rs`):** MG3 sends `setNightMode night=true` during initial CarPlay bring-up (`0.78–1.0 s`), 6–12 s before Wireless AA connects on `:5288`; `AaBridgeHandle` dropped `AaInputCmd::NightMode` while `active_tx` was `None`, and AirPlay `/info` `nightMode` was not seeded at handshake. Added `Arc<AtomicBool>` latched state in `AaBridgeHandle::send_input`, `AaSession::set_initial_night_mode(bool)` applied before `SENSOR_NIGHT_MODE` subscription, `Client::handshake` initial `/info` `parse_night_mode_flag` push, and `on_car_night_mode` tracing.
  2. **Eliminated Occasional Stutter & Frame Freezes (`cp2aa-cpufreq.service`, `cpufrequtils`, `session.rs`, `runner.rs`, `ring.rs`, `carplay.rs`):** Raised H616 `policy0` `scaling_min_freq` from `480 MHz` to `816 MHz` (`schedutil` up to `1200 MHz`) via rootfs systemd/cpufrequtils units; increased AA `max_unacked` (`4 -> 8`) and `ConnMsg` `sync_channel` (`64 -> 256`); added up-to-15 `try_recv()` batch draining per `drive_session` tick; added `VideoRing::idr_resync_requested` / `take_idr_resync_requested()` so orphaned P-frame drops trigger immediate CarPlay IDR requests; and drained up to 7 additional queued frames per `carplay.rs` tick.
  3. **Fixed Discord / VoIP BT HFP SCO Silent Mic & Speaker (`customize-image.sh` + ROM rootfs + `bt_wireless.rs`, `audio.rs`):** Patched `g_sys_sco_transmit_mode = 0 -> 1` in both `/lib/firmware/bt_configure_pskey.ini` and `/lib/firmware/uwe5621ds/bt_configure_pskey.ini` on rootfs so `UWE5622`/`Marlin3` routes SCO audio over HCI/UART (`BTPROTO_SCO`) instead of unconnected PCM pins (**requires flashing the `v0.8.10` image**, not just daemon OTA); switched HFP HF SDP `Features` from `0x0020` (mSBC) to `0x0010` (CVSD) matching `BT_VOICE_CVSD_16BIT`; added `AudioRing::clear_call_buffers()` at SCO start, timed `20 ms` (`sco_fallback_tx_samples`) TX pacing independent of RX arrival, and first-RX / packet telemetry (`bt: HFP SCO first RX packet`).

---

## Active continuation: OPi-CP2AA v0.8.9 — Wireless AA Self-Healing TCP/BT Reconnect, Viewport Touch Offset Fix & Bluetooth HFP SCO Discord Mic/Speaker Bridge (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-23)

- **Branches:** `main` (`v0.8.9`; prior `v0.8.8`, `v0.8.7` `2d2f249`, `v0.8.6` `13ddd37`, `v0.8.5` `b6ea0ab`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Verification Gates (`opi-cp2aa-cross:v087-gcc`, `debian:bookworm-slim` + native `gcc-aarch64-linux-gnu` / `g++-aarch64-linux-gnu` Bookworm glibc 2.36 + `rustc 1.85.1`):**
  - `cargo fmt --all -- --check`: passed (`0` diffs).
  - `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `245 passed; 0 failed`** (`aa_sink` `44`, `bridge_core` `12`, `carplay_target` `124`, `cp2aa_daemon` lib `63` + bin `2`).
- **ARM64 ELFs & `v0.8.9` ROM (`dist/`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.9`: `7,809,808` B, SHA-256 `d1d89222a00be7f3d4f34c33e007da74d031f201e15057229bf8abe5b9c28f7b` (`AArch64`, QEMU `cp2aa-daemon 0.8.9`; highest dynamic symbol `GLIBC_2.35`).
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.9`: `723,408` B, SHA-256 `6df76110d9c3b0710505f09fb9c9069bda523dda78df57c29bc78c2c74fb5afd` (`AArch64`, highest dynamic symbol `GLIBC_2.34`).
  - `dist/OPi-CP2AA-v0.8.9-orangepizero2.img` (patched from `v0.8.8`): `3,221,225,472` B, SHA-256 `fe0705d66fe530c71c7d822e03c227ce86ef63009b91ff9439106c9d0b202bf5`.
  - `dist/OPi-CP2AA-v0.8.9-orangepizero2.img.xz`: `515,017,132` B, SHA-256 `84931c71ad9a91878e55f13b715455f05858c383904f89f6f2b17d666b4d5ab7` (`OPi-CP2AA-v0.8.9-orangepizero2.img.xz.sha256` written, `xz -t` OK, `sha256sum -c` OK).
  - `scripts/verify-rom.sh /mnt/d/Works/carplay/dist/OPi-CP2AA-v0.8.9-orangepizero2.img /mnt/d/Works/carplay 0.8.9`: **`PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`** (`deno 2.9.8`, `yt-dlp 2026.10.26`, `/` `1021M` avail `63%`).
- **4 Real-Car Fixes Implemented in `v0.8.9` (`v0.8.8` SD-Card Forensics: 2019 MG3 Desay SV `AS22` + OPPO Find N6):**
  1. **Eliminated 10–15 s Stale-TCP Reconnect Freezes & Tight Ping False-Drops (`session.rs`, `runner.rs`, `carplay.rs`):** Relaxed GAL `PingConfiguration` (`timeout_ms = 12_000`, `interval_ms = 4_000`, `high_latency_threshold_ms = 1_000`, `tracked_ping_count = 5`) for shared `UWE5622` 5 GHz AP + 2.4 GHz BT radio; set `TCP_USER_TIMEOUT = 8_000 ms` on `:5288` sockets; added `ActiveTcpAbort` instant preemption in `cp2aa-aa-tcp` so a re-dialing phone immediately terminates any stale session instead of blocking 10–15 s; added `20 s` stale-RX watchdog in `drive_session`; reduced `carplay.rs` `wait_pop_or_wake` timeout `200 ms -> 100 ms`.
  2. **Automatic Recovery From Unexpected Wireless AA Drops (`runner.rs`, `bt_wireless.rs`, `session.rs`):** `drive_session` returns structured `SessionOutcome` (`restart_requested`, `was_connected`, `clean_phone_byebye`, `was_native_paused`). Unexpected TCP closes (`ECONNRESET` / EOF without `MSG_BYEBYE_REQUEST` or `VIDEO_FOCUS_NATIVE`) wait `1.5 s` (`WIRELESS_AA_RECONNECT_GRACE`) for the phone to re-dial `:5288`, then set `aa_reconnect_requested` automatically; `bt_wireless.rs` runs up to `BT_AA_RECONNECT_MAX_RETRIES = 3` bounded Stage-1/Stage-2 attempts every `12 s` (`BT_AA_RECONNECT_RETRY_DELAY`), clearing retries once AA streams.
  3. **Margin-Aligned AA Viewport Touch Mapping (`session.rs`):** Added `AaConfig::active_viewport()` returning `(active_w, active_h, mw/2, mh/2)` (`800×400` offset `(0, 40)` for default `800×480 margin_h = 80`), advertised active dimensions in `ServiceDiscoveryResponse.channels` `TouchScreen`, and updated `on_car_touch()` to scale panel HID coords onto full `(pw, ph)` before subtracting `(off_x, off_y)` clamped to `[0, active - 1]` — eliminating the ~27–31 px vertical offset on dock/top-bar taps.
  4. **Bluetooth HFP SCO Full-Duplex Call Audio Bridge for Discord / VoIP (`bt_wireless.rs`, `audio.rs`, `airplay/client.rs`):** Added `run_sco_audio_bridge` listening on Linux `BTPROTO_SCO` (`BT_VOICE_CVSD_16BIT`), toggling `AudioRing::set_call_active(true/false)` on SCO connect/close and bridging `8 kHz` SCO PCM <-> `48 kHz` voice / `16 kHz` car mic queues (`push_voice_8k_mono_s16le` / `pull_mic_8k_mono_s16le`). `CarPlay` (`airplay/client.rs`) dynamically switches main audio to MG3's bidirectional `telephony` (`0x114`, `16 kHz mono`, `VOICE_PHONE_CALL`) during active calls with automatic `speechRecognition` / media fallback.

---

## Previous continuation: OPi-CP2AA v0.8.8 — 2-Stage Wireless AA Display Auto-Reconnect, Right-Rail `margin_h` Presets & Live Translucent YouTube Player Overlay (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-22)

- **Branches:** `main` (`v0.8.8`; prior `v0.8.7` `2d2f249`, `v0.8.6` `13ddd37`, `v0.8.5` `b6ea0ab`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Verification Gates (`opi-cp2aa-cross:v087-gcc`, `debian:bookworm-slim` + native `gcc-aarch64-linux-gnu` / `g++-aarch64-linux-gnu` Bookworm glibc 2.36 + `rustc 1.85.1`):**
  - `cargo fmt --all -- --check`: passed (`0` diffs).
  - `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `236 passed; 0 failed`** (`aa_sink` `38`, `bridge_core` `12`, `carplay_target` `121`, `cp2aa_daemon` lib `63` including 4 new `yt_overlay::tests` + bin `2`).
- **ARM64 ELFs & `v0.8.8` ROM (`dist/`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.8`: `7,809,448` B, SHA-256 `5a5493daefcd1fabdbf604a5e44f6b741c6e73309a1be71edffc0799e8bfd686` (QEMU `cp2aa-daemon 0.8.8`; highest dynamic symbol `GLIBC_2.35`).
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.8`: `723,408` B, SHA-256 `45bd9955afa7a4cad04042ce781c9e54daab21ff57cad2b49fbd9d8580c8aa5e` (highest dynamic symbol `GLIBC_2.34`).
  - `dist/OPi-CP2AA-v0.8.8-orangepizero2.img` (patched from `v0.8.7`): `3,221,225,472` B, SHA-256 `d309541f05c0b33155801e1bceb3167a7d89f0169b3c46f0c3c5be2058e04ae4`.
  - `dist/OPi-CP2AA-v0.8.8-orangepizero2.img.xz`: `515,009,216` B, SHA-256 `491af8d9952523aa894dbda25cd0573cf54c586129580c88dbe4246bf7c91aad` (`OPi-CP2AA-v0.8.8-orangepizero2.img.xz.sha256` written, `xz -t` OK, `sha256sum -c` OK).
  - `scripts/verify-rom.sh /mnt/d/Works/carplay/dist/OPi-CP2AA-v0.8.8-orangepizero2.img /mnt/d/Works/carplay 0.8.8`: **`PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`** (`deno 2.9.8`, `yt-dlp 2026.10.26`).
- **3 Real-Car Fixes Implemented in `v0.8.8` (2019 MG3 Desay SV `AS22` + OPPO Find N6):**
  1. **Guaranteed 2-Stage Wireless AA Auto-Reconnect on Display Change (`session.rs`, `runner.rs`, `bt_wireless.rs`, `web.rs`, `hud.rs`):** Removed `ByeByeRequest` on display reload (`AaSession::request_reload()` closes TCP `:5288` cleanly + `250 ms` settle without suppressing phone auto-reconnect), keeps open `aa:*` RFCOMM sockets for Stage 1 fast re-trigger (`WifiStartRequest` resent in ~2–3 s without dropping HFP/PAN), arms a `4 s` `aa_reconnect_deadline` for Stage 2 automatic fallback (`trigger_all_rfcomm_disconnects` + `Device1.Disconnect()` + `1.5 s` + `connect_hfp_ag()`), adds `AaBridgeHandle::trigger_wireless_reconnect()`, and includes `margin_px` + disconnected-BT reconnect in Web UI & HUD display actions.
  2. **Right-Side Vertical Taskbar Widescreen Presets (`config.rs`, `session.rs`, `hud.rs`, `index.html`):** Defaults to `(800, 480, 30, 140, 80)` (`margin_px = 80` even `0..=240` validated, giving an `800×400` `2.00:1` `914×457 dp` viewport so Android Auto Coolwalk docks the taskbar vertically on the right for `driver_position = 1` RHD), alongside 4 switchable presets (`800×480 Right Rail`, `800×480 Full`, `1280×720 Right Rail` with `margin_h = 100`, `1280×720 Full`) in HUD and Web UI (`Margin H` control).
  3. **Live Translucent YouTube Overlay Over Playing Video (`yt_overlay.rs`, `youtube.rs`, `carplay.rs`, `hud.rs`, `lib.rs`):** Post-`AvPacer` Rust YUV420 compositor (`openh264` Decoder/Encoder + `ab_glyph` premultiplied RGBA -> cached `(w, h)` YUVA bitmap + fixed-point YUV420 blend) renders translucent cinema controls (`-15s`, `Play/Pause`, `+15s`, draggable red progress scrubber committing `YoutubeCmd::SeekTo` on finger release, `< รายการ`, `Quality`, `หน้าแรก`, `■ หยุด`, `[ ◀ Android Auto ]`) directly on top of the live playing (or frozen paused/seeking) video (`cp2aa-yt-ov` repaint thread + `YoutubeHandle::on_overlay_touch` + `-g 30` IDR-synchronized transition back to zero-overhead raw `ffmpeg` passthrough).

---

## Previous continuation: OPi-CP2AA v0.8.7 — `< 600 dp` Landscape AA Presets, `2.5 s` Debounced `DEVICE_SWITCH` + BT RFCOMM Reload, 15 s BT PAN Flap Guard & Offline->Online YouTube Retry (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-22)

- **Branches:** `main` (`v0.8.7`; prior `v0.8.6` `13ddd37`, `v0.8.5` `b6ea0ab`, `v0.8.4` `6c847c1`, `v0.8.3` `1d773d8`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Verification Gates (`opi-cp2aa-cross:v087-gcc`, `debian:bookworm-slim` + native `gcc-aarch64-linux-gnu` / `g++-aarch64-linux-gnu` Bookworm glibc 2.36 + `rustc 1.85.1`):**
  - `cargo fmt --all -- --check`: passed (`0` diffs).
  - `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `232 passed; 0 failed`** (`aa_sink` `38`, `bridge_core` `12`, `carplay_target` `121`, `cp2aa_daemon` lib `59` + bin `2`).
- **ARM64 ELFs & `v0.8.7` ROM (`dist/`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.7`: `7,415,968` B, SHA-256 `169b052ed6d11fab3f0755d28ffcdf0be1d6016afd87ff5b5cbdff9dfa982a88` (QEMU `cp2aa-daemon 0.8.7`; highest dynamic symbol `GLIBC_2.35`).
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.7`: `723,408` B, SHA-256 `70dd7c466f1e71bdc7b9afca0953f6afec3f1f4275505ea7d5ffddb840b922e2` (highest dynamic symbol `GLIBC_2.34`).
  - `dist/OPi-CP2AA-v0.8.7-orangepizero2.img` (patched from `v0.8.6`): `3,221,225,472` B, SHA-256 `54353c18300e6e984075c98aea0775e0f378a33aa3c2dad357a87b4ed1a91080`.
  - `dist/OPi-CP2AA-v0.8.7-orangepizero2.img.xz`: `514,887,612` B, SHA-256 `aea5f8a189ab6227ac3139ff284f752d7b040bed3486fbef4621d13904e877c0` (`OPi-CP2AA-v0.8.7-orangepizero2.img.xz.sha256` written).
  - `scripts/verify-rom.sh /mnt/d/Works/carplay/dist/OPi-CP2AA-v0.8.7-orangepizero2.img /mnt/d/Works/carplay 0.8.7`: **`PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`** (`deno 2.9.8`, `yt-dlp 2026.10.26`).
- **`v0.8.6` Real-Car Forensics (`dist/MG3-logs/20261122-sd-v086/` — [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261122-sd-v086/FORENSIC_FACTS.md)) & 5 Verified `v0.8.7` Fixes:**
  1. **`< 600 dp` Landscape AA Presets (`config.rs`, `session.rs`, `hud.rs`, `index.html`):** Replaced `800×480 @ 108 DPI` (`711 dp` logical height -> forced AA stacked tall-tablet mode) with `800×480 @ 140 DPI` default (`549 dp`) and 4 presets (`800×480 @ 140/160 DPI`, `1280×720 @ 220/200 DPI` @ `30 fps`), plus Web UI note to disable phone AA *Taskbar widgets* if a right-side rail is desired.
  2. **`2.5 s` Display Debounce + Clean Wireless AA Reload (`hud.rs`, `session.rs`, `runner.rs`, `bt_wireless.rs`):** Cycling Display on HUD now arms a `2.5 s` debounce (`APPLY Xs` pill, flushed early on tapping `[ ◀ Android Auto ]`), sends `ByeByeRequest { reason: 2 }` (`DEVICE_SWITCH`) with `80 ms` TCP flush settle, and closes stale BT `aa:*` RFCOMM channels while preserving `hfp:*` so Wireless AA auto-reconnects cleanly instead of hanging 23–45 s.
  3. **15 s BT PAN Flap Stability Window (`bt_wireless.rs`):** Added `BT_NAP_FLAP_WINDOW` (`15 s`) verification in `reconcile_nap_stability` + `poll_devices_and_connect` so transient `bnep0` links dropped by the phone `< 1 s` after `Network1.Connect("nap")` escalate backoff instead of resetting backoff and hammering BT every `5 s` while AA streams.
  4. **YouTube Offline->Online BT PAN & Auto-Search Retry (`hud.rs`):** Tapping YouTube offline now triggers `trigger_bt_pan_connect()` (instead of passive `nudge_bt_pan()`), and `hud_browse_auto_search()` fires a fresh search (`YT_INITIAL_QUERY` fallback if `yt_query` empty) on `yt_online` `false -> true` transitions even after `yt_initial_search_done` was already set.
  5. **Enlarged Diagnostics Top Hitboxes (`hud.rs`):** Expanded `RECT_DIAG_SAVE` / `RECT_DIAG_DONE` (`h=46`, `y=58..104`) with `contains_padded(..., 6)` on Diagnostics buttons and `RECT_YT_BACK` so edge taps observed in car logs (`736, 105`) register reliably.

---

## Previous continuation: OPi-CP2AA v0.8.6 — Smooth YouTube `AvPacer` + Constrained Baseline, 108 DPI Right-Dock AA Presets (`ByeBye` Restart), Thai Preset Chips & USB0 Recovery Dwell (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-22)

- **Branches:** `main` (`v0.8.6`; prior `v0.8.5` `b6ea0ab`, `v0.8.4` `6c847c1`, `v0.8.3` `1d773d8`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Verification Gates (WSL2 Ubuntu 24.04 x86_64 toolchain matching `docker/Dockerfile.cross`: `rustc 1.85.0`, `zig 0.13.0`, `cargo-zigbuild 0.19.8`):**
  - `cargo fmt --all -- --check`: passed (`0` diffs).
  - `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `230 passed; 0 failed`** (`aa_sink` `36`, `bridge_core` `12`, `carplay_target` `121`, `cp2aa_daemon` lib `59` + bin `2`).
- **ARM64 ELFs & `v0.8.6` ROM (`dist/`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.6`: `7,519,920` B, SHA-256 `9f31fa93b9dfec6a3fccafd27373c0e031d7e34bebf8dcf33437b8d4125c27da` (QEMU `cp2aa-daemon 0.8.6`).
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.6`: `707,568` B, SHA-256 `aa0b88154d466e69ed7848a3b8a66eacd3bf044d30ab865267fd5729797b5cb2`.
  - `dist/OPi-CP2AA-v0.8.6-orangepizero2.img` (raw uncompressed image kept for flashing): `3,221,225,472` B, SHA-256 `ae984f40582fefadec23d3e85157cc9f93bc5599938f2dcd29ecf3af001efe2f`.
  - `dist/OPi-CP2AA-v0.8.6-orangepizero2.img.xz`: `514,021,656` B, SHA-256 `de69a8b56fc209bbb09436091398c92c95f8090fb259fa62b0fe5a8581aae2ca` (`xz -t` OK, `sha256sum -c` OK).
  - `scripts/verify-rom.sh /mnt/d/Works/carplay/dist/OPi-CP2AA-v0.8.6-orangepizero2.img /mnt/d/Works/carplay 0.8.6`: **`PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`** (`deno 2.9.8`, `yt-dlp 2026.10.26`).
- **`v0.8.5` Real-Car Forensics (`dist/MG3-logs/20261121-sd-v085/` — [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261121-sd-v085/FORENSIC_FACTS.md)) & `v0.8.6` Fixes:**
  - Verified across 6 physical boots: CarPlay `1024×600` in `4.23–4.46 s` (`6/6`), BT HFP reconnect `2.11–3.24 s` (`5/5`), Wireless AA `9.47–10.98 s` (`30.00 fps` peak), BT PAN `bnep0` `9.55–11.02 s` (`6/6`), `CH_INPUT` `0.723 ms` avg (`n=202`), SoC `44.1–68.0°C` (mean `55.0°C`).
  1. **Smooth YouTube A/V Playback (`crates/carplay-target/src/audio.rs`, `crates/cp2aa-daemon/src/youtube.rs`):** Raised `AudioRing` media buffer to `1,000 ms` (`48_000` stereo frames) so `487 ms` `itag 18` bursts never truncate (`38.5%` silence dropouts fixed); removed `ffmpeg -re` stalls and forced Constrained Baseline transcoding (`-level 3.0 -bf 0 -x264-params ref=1:cabac=0:bframes=0:scenecut=0`, `420k`/`1200k`) across `itag 18` & HLS because live `avcC` inspection proved `itag 18` carries `Main 0x4D` CABAC / B-frames disguised as `avc1.42001E`; added `AvPacer` (`1.5 s` preroll/rebuffer, `3.5 s` soft / `12 s` hard high-water, `80 ms` / `3,840 B` audio pacing, `150 ms` underrun guard) + FLV `i24` CTS offset handling.
  2. **`108 DPI` RHD Right-Side Taskbar & Live `RestartSession` (`config.rs`, `session.rs`, `runner.rs`, `hud.rs`, `web.rs`, `index.html`):** Changed default `aa_dpi` to `108` (`80..=400` validated) so Android Auto `800×480` docks the taskbar on the right (`driver_position: Some(1)`); expanded HUD/Web display presets to `(800x480@30/108dpi Right, 800x480@30/140dpi Bottom, 1280x720@30/160dpi, 1280x720@60/160dpi)` triggering live `ByeByeRequest` AA reconnect without dropping CarPlay USB0.
  3. **Thai YouTube Preset Chips, `Restart Bridge` USB0 Fix & WSL2 mDNS Guard (`hud.rs`, `index.html`, `bringup.rs`, `airplay/mdns.rs`):** Set `YT_INITIAL_QUERY = "โหนกระแส"` and 4 wide preset chips (`โหนกระแส`, `ข่าวสด`, `การ์ตูน`, `หนัง`); removed premature `reenable_usb1_port()` + raised FlexConnect Hi-Z dwell to `2,000 ms` in `recover_lingering_host()`; guarded `IFF_LOOPBACK` in `iface_ipv4()`.

---

## Previous continuation: OPi-CP2AA v0.8.5 — 3-Tier Native InnerTube/HLS YouTube Playback, Instant Fullscreen, `#0F0F0F` Dark HUD & Thai Kedmanee Keyboard (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-21)

- **Branches:** `main` (`v0.8.5`, pending final commit; prior `v0.8.4` `6c847c1`, `v0.8.3` `1d773d8`, `v0.8.2` `4092b79`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust & Syntax Verification Gates (`opi-cp2aa-cross:latest`, `task-2394`):**
  - `sh -n` / `bash -n`: OK; `0` CRLF bytes (`CR=0`).
  - `cargo fmt --all -- --check`: passed (`0` diffs); `cargo clippy --locked --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --locked --workspace`: `225 passed; 0 failed`** (`aa_sink` `35`, `bridge_core` `12`, `carplay_target` `120`, `cp2aa_daemon` lib `56` + bin `2`); `hud::tests` **`11 passed; 0 failed`**, `0` OpenH264 warnings.
  - `cargo metadata --locked`: `251` pkgs (`0` sole GPL/LGPL/AGPL crates; only `r-efi 6.0.0` `MIT OR Apache-2.0 OR LGPL-2.1-or-later`).
- **Live Linux Docker YouTube Smoke Test (`ffmpeg 5.1.9-0+deb12u1`, `task-2393`, `YT_SMOKE_ALL_PASS`):**
  - **VOD (`8XXPxLLgwt8`):** `ANDROID 20.10.38` extract **`183 ms`**, `itag 18` `640x360` `Zero-Copy`, **`268 ms` TTFF**, `25` frames/`1` IDR, `187,180` B PCM (`48 kHz 2ch s16le`), `0` stderr errors.
  - **Live HLS (`rFZHOHl-L8A`):** `ANDROID 20.10.38` extract **`308 ms`**, `640x360` `is_live=true`, **`1,481 ms` TTFF**, `15` frames/`1` IDR, `191,636` B PCM, `0` stderr errors.
- **ARM64 ELFs & Armbian `v0.8.5` ROM (`dist/`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.5`: `7,507,024` B, SHA-256 `a7d8e0d1d2dc6673dfee0e8a54eb7a02d5484bde31ccfd24d2cc597961d8a79a` (`cp2aa-daemon 0.8.5`)
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.5`: `707,768` B, SHA-256 `aaa4e1efcb3475e66e7f55b1cc5a33f30c0ce0139d950d242749b04305aa500f` (`cp2aa-ctl 0.8.5`)
  - `dist/OPi-CP2AA-v0.8.5-orangepizero2.img.xz`: `594,501,948` B, SHA-256 `56253f1420b70e66da64a75acc2f4b802ec2d9794cdeb34b7b5e58dbdf34c62b`
  - `dist/OPi-CP2AA-v0.8.5-orangepizero2.img` (pre-decompressed raw image kept in `dist/`): `3,221,225,472` B, SHA-256 `0abf6349befef2894eb3297f5e7e7e83b8256177b4c3dcdc6006c952174ae2f7` (`P1` `afb50c9b...`, `P2` head `a1a178dc...`)
  - `scripts/verify-rom.sh /work/dist/OPi-CP2AA-v0.8.5-orangepizero2.img /work 0.8.5`: **`PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`** (`uInitrd` `13,768,386` B, `/boot` `128M`/`62M` avail, `/` `2.8G`/`1021M` avail `63%`, `deno 2.9.8`, `yt-dlp 2026.10.26`, `ffmpeg 5.1.9-0+deb12u1`).
- **`v0.8.4` Live MG3 Forensics & `v0.8.5` Engineering Highlights:**
  1. **`v0.8.4` Live MG3 Forensics (`dist/MG3-logs/20261120-sd-v084/` — [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261120-sd-v084/FORENSIC_FACTS.md)):** Verified `cp2aa-bt-addr-fix` (`35:DA:9A:F9:56:C0 -> 36:DA:9A:F9:56:C0`), first-try `bnep0` BT PAN (`0` retries), HTTP `Date:` clock sync (`+9,205 s` -> `2026-11-20 16:48:08 UTC`), and live search/`mqdefault.jpg` thumbnails working; isolated playback failures to `/usr/bin/python3` (`yt-dlp`) exact `30 s` timeouts (`CP2AA-DAEMON.log:108, 148`) plus async overlay tap race (`RECT_OV_FULLSCREEN`).
  2. **3-Tier Native InnerTube `player` + HLS + `ffmpeg` Latency (`crates/cp2aa-daemon/src/youtube.rs`, `os-image/overlay/usr/local/sbin/cp2aa-data-init`, `scripts/verify-rom.sh`):** Direct `ANDROID 20.10.38` -> `IOS 20.10.4` `/youtubei/v1/player` extraction + `.m3u8` master selection (`is_live`), hardened `yt-dlp` fallback (`HOME=/tmp`, `DENO_DIR=/data/youtube/deno`, `--cache-dir /data/youtube/cache`, `45 s`), `192×108` thumbnails, and `-fflags +genpts -analyzeduration 1000000`.
  3. **YouTube `#0F0F0F` Dark Theme, Instant Fullscreen & 4-Layer Thai Kedmanee / EN Keyboard (`crates/cp2aa-daemon/src/{hud,web}.rs`, `crates/cp2aa-daemon/assets/index.html`, `Cargo.{toml,lock}`, `README.md`, `docs/*.md`):** Full-screen YouTube Dark browse with `184×104` rounded thumbnails & circular channel avatars, Theater `YoutubeView::Loading` + `2 s` launch grace -> automatic immediate Full Screen on first IDR, `4×12` Thai Kedmanee Normal/Shift + EN QWERTY keyboard (default Thai) with logical-order Thai tone-mark stacking (`น้ำ`, `กี้`), `0` missing TTF glyphs (vector icons), `RECT_AA_RETURN_BUBBLE` clearance preserved.
- **Cleanup & Preserved Assets:** Deleted superseded `v0.8.4` artifacts (`dist/OPi-CP2AA-v0.8.4-orangepizero2.img*`, `dist/cp2aa-daemon-v0.8.4`, `dist/cp2aa-ctl-v0.8.4`); preserved `v0.6.1`, `v0.7.0`, `cp2aa-companion-v0.7.0.apk`, `v0.5.7`, `dist/cp2aa-{daemon,ctl}-v0.6.1`, `dist/cp2aa-{daemon,ctl}-v0.7.0`, `dist/aa-cert/*`, and `dist/MG3-logs/**` (`23` entries).

---

## Previous continuation: OPi-CP2AA v0.8.4 — Unicast `sunxi_addr` BT MAC (`cp2aa-bt-addr-fix`), Hero YouTube Bento HUD & Streaming BT PAN Discipline (`main` `6c847c1`, `AUTO_STEP_SCHEMA = 56`) (2026-11-20)

- **Branches:** `main` (`v0.8.4` `6c847c1`; prior `v0.8.3` `1d773d8`, `v0.8.2` `4092b79`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Docker Gate (`opi-cp2aa-cross:latest`, isolated `:ro` `/src`):**
  - `sh -n`/`bash -n` OK; `cargo fmt --all -- --check`: passed (`0` diffs); `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace --locked`: `220 passed; 0 failed`** (`aa_sink` `35`, `bridge_core` `12`, `carplay_target` `120` including deterministic polling fix in `bringup.rs` after an earlier parallel CPU-contention timing flake on `120 ms` sleep, `cp2aa_daemon` lib `51` + bin `2`).
  - `cargo test -p cp2aa-daemon --lib hud::tests -- --nocapture`: **`10 passed; 0 failed`**, `0` OpenH264 warnings.
  - `cargo metadata --locked --format-version=1`: `251` pkgs, `0` sole GPL/LGPL/AGPL crates (only `r-efi 6.0.0` `MIT OR Apache-2.0 OR LGPL-2.1-or-later`).
- **ARM64 ELFs (`aarch64-unknown-linux-gnu.2.36`, QEMU `--version` `0.8.4`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.4` (`7,443,584` B): SHA-256 `0bd1eb700798c89f9d16696526e41989f09969d72b5480a39bb2e6e95c01f0dd`
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.4` (`707,768` B): SHA-256 `228d0e9d98b548b654eb20f5231804c8b062aaa4f5f1114aed0668abf4ecaa85`
- **Armbian `v0.8.4` ROM (`opi-cp2aa-armbian:build-v0.3.0`, Armbian `6.12.58-current-sunxi64`, `3072 MiB`):**
  - `dist/OPi-CP2AA-v0.8.4-orangepizero2.img.xz` (`593,813,860` B): SHA-256 `bfe8be44d959fcd0abaf3dfab5c5989193b87241243ba78107a130f9cc78ec16` (`sha256sum -c`: `OK`)
  - **`/work/scripts/verify-rom.sh /tmp/verify084.img /work 0.8.4`: `PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`**
    - Details: `fsck.fat` (`182 files, 33986/65398 clusters`), `e2fsck` (`35025/188416 files, 472145/752640 blocks`), rootfs `2.8G` (`1.7G` used `63%`, `1,070,477,312` B / `1021M` avail), `/boot` `128M` (`defaults,ro`, `62M` avail, `/boot/CP2AA-RELEASE.txt` `OPi-CP2AA v0.8.4 Production Appliance ROM`, `uInitrd` `13,767,771` B, `cp2aa-mode.txt`=`carplay` `282` B); QEMU `cp2aa-daemon 0.8.4`, `cp2aa-ctl 0.8.4`, `deno 2.9.8`, `yt-dlp 2026.10.26`, `ffmpeg 5.1.9-0+deb12u1`; `cp2aa-bt-addr-fix` (`755`), `cp2aa-bt-addr-fix.service` (`644`, enabled in `sysinit.target.wants` & `multi-user.target.wants`), `aw859a-bluetooth.service.d` (`755`) / `10-cp2aa-addr.conf` (`644`), 18-byte `addr_bt` mock checks (`35:DA:...->36:DA:...`, `00:...->02:...`, `34:...` unchanged), `/etc` `755`, `/etc/bluetooth` `555`, `/etc/cp2aa/aa` `755`, `headunit.crt` (`644`, `1,159` B, `85b5043a...`) & `headunit.key` (`600`, `1,675` B, `9e837a17...`), `NODE_ABSENT_OK`.
- **`v0.8.3` Live MG3 SD Forensics & Root-Cause Fixes (`dist/MG3-logs/20261120-sd-v083/` — [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261120-sd-v083/FORENSIC_FACTS.md), [`ENGINEERING_FEASIBILITY.md`](./dist/MG3-logs/20261120-sd-v083/ENGINEERING_FEASIBILITY.md)):**
  - Verified across 2 boots (`0891fc76-...`, `f6766308-...`) that `v0.8.3` fixed car-restart HFP reconnect (`+1.462 s` attempt -> `+3.982 s` `HFP AG` -> `+9.729 s` Wireless AA live H.264 on `.61`, `0` backoff retries, `0` `.35`, `0` `0x0c7a`/`0x0a`/`0x0b`), touch latency (`78` pairs `0–2 ms`, avg `0.730 ms` in Boot 2, `15` sustained drags `moves=26..135`), CarPlay bring-up (`P0` `3.565–4.018 s` -> `1024x600`, `0` disconnects, `0` unexpected USBMON errors), and thermals (`59.030°C` steady); isolated the remaining BT PAN failure to `sunxi_addr.ko` leaving `"bt"` (`flag=0`) unmasked -> multicast `hci0` `BD_ADDR` `35:DA:9A:F9:56:C0` (`0x35 & 0x01 == 1`) rejected synchronously by `eth_validate_addr()` inside `bnep_if_up()` with `-EADDRNOTAVAIL (-99)` after `OPPO Find N6` already returned `BNEP_SETUP_CONN_RSP(SUCCESS)`:
    1. **Unicast BT MAC Pre-Attach Fix (`cp2aa-bt-addr-fix`, `cp2aa-bt-addr-fix.service`, `aw859a-bluetooth.service.d/10-cp2aa-addr.conf`, `cp2aa-bt-init`, `cp2aa-selftest`, `customize-image.sh`, `scripts/verify-rom.sh`):** Before `aw859a-bluetooth.service` (`hciattach_opi`), masks multicast/all-zero/broadcast `/sys/class/addr_mgt/addr_bt` (`(B0 & 0xFE) | 0x02`, e.g. `35:DA:... -> 36:DA:...`) via exact 18-byte sysfs write + readback verification; warns via `logger -t cp2aa-bt-init` on `br-pan` MAC errors; dumps `addr_mgt` + service statuses in `cp2aa-selftest`.
    2. **Upgrading / 1-Time BT Re-Pair Notice:** `cp2aa-bt-addr-fix` changes affected boards' `addr_bt` from `35:... -> 36:...` (locally-administered unicast) before `hciattach_opi`, so phones previously paired to `v0.8.2`/`v0.8.3` must **Forget / Unpair `OPi-CP2AA` once** on upgrade and re-enable **Bluetooth Tethering + Allow internet access**.
    3. **Streaming-Aware BT PAN Discipline & Diagnostics (`crates/aa-sink/src/bt_wireless.rs`):** Logs `tracing::warn!` on `sync_br_pan_mac_with_adapter` `ip link set dev br-pan` failures, caps unsolicited `Network1.Connect("nap")` retries at `BT_NAP_AUTO_MAX_ATTEMPTS_WHILE_STREAMING = 4` (`[5, 10, 15, 30]`s) while `aa_streaming == true` (auto-resuming when leaving AA projection, on device reconnect, or on manual `Retry BT Net`), adds a `1s` manual `RetryBtPan` debounce, and surfaces clear local `hci0` unicast diagnostics on `EADDRNOTAVAIL`/`(99)`.
    4. **`1 + 3` Hero YouTube Bento HUD & Test Stabilization (`crates/cp2aa-daemon/src/{hud,web}.rs`, `assets/index.html`, `crates/carplay-target/src/bringup.rs`, `Cargo.toml`, `README.md`, `docs/**`):** Replaced the uniform 4-card grid with a `496×196` `RECT_CARD_YOUTUBE` Hero Banner (`102×70` crimson squircle + `33×25` AA play triangle, live status pill & CTA pill) above `3` `156×158` utility tiles (`Display`, `Health`, `Restart`), preserving `RECT_AA_RETURN_BUBBLE` clearance; updated workspace version to `0.8.4`; replaced the fixed `120 ms` sleep in `deferred_log_worker_batches_normal_writes_and_syncs_warn_error` with bounded `10 ms` polling up to `1 s`.
- **Cleanup & Preserved Assets:** Deleted superseded `v0.8.3` artifacts (`dist/OPi-CP2AA-v0.8.3-orangepizero2.img.xz*`, `dist/cp2aa-daemon-v0.8.3`, `dist/cp2aa-ctl-v0.8.3`); preserved `v0.6.1`, `v0.7.0`, `v0.5.7`, `cp2aa-companion-v0.7.0.apk`, `dist/aa-cert/*`, `dist/MG3-logs/**`, and `E:`/`Harddisk1`.

---

## Previous continuation: OPi-CP2AA v0.8.3 — Dual BT PAN (`PANU`/`br-pan` + `NAP`), Fast `0x111F` BT Reconnect, Zero-Wait `CH_INPUT` Touch Queue & YouTube Cache (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-20)

- **Branches:** `main` (`v0.8.3` `1d773d8`; prior `v0.8.2` `4092b79`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Docker Gate (`opi-cp2aa-cross:latest`, isolated `:ro` `/src` copy):**
  - `cargo fmt --all -- --check`: passed (`0` diffs); `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `220 passed; 0 failed`** (`aa_sink` `35`, `bridge_core` `12`, `carplay_target` `120`, `cp2aa_daemon` lib `51` + bin `2`).
  - `cargo test -p cp2aa-daemon hud::tests -- --nocapture`: **`10 passed; 0 failed`**, `0` OpenH264 warnings.
  - `cargo metadata --locked`: `251` pkgs, `0` sole GPL/LGPL/AGPL crates (only `r-efi 6.0.0` dual/tri-licensed `MIT OR Apache-2.0 OR LGPL-2.1-or-later`).
- **ARM64 Release ELFs (`aarch64-unknown-linux-gnu.2.36`, QEMU `--version` verified `0.8.3`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.3` (`7,431,104` B): SHA-256 `f18f3a048f2b1c0e39d644c1687c2a631ccc2269ce7150ad2dd94891b019cd83`
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.3` (`707,768` B): SHA-256 `c32aebf62cb4c8e84f88767b98b4726854d4e71956a3fa33195f73a27482b5ed`
- **Armbian `v0.8.3` ROM (`opi-cp2aa-armbian:build-v0.3.0`, Armbian `6.12.58-current-sunxi64`, `3072 MiB`):**
  - `dist/OPi-CP2AA-v0.8.3-orangepizero2.img.xz` (`594,049,484` B): SHA-256 `c3fa5b0f396b5353a82be66b2cc498f9046bd2624fbf7be26480cbb0c403a58a` (`sha256sum -c`: `OK`)
  - **`/work/scripts/verify-rom.sh /tmp/verify083.img /work 0.8.3`: `PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`**
    - Details: `fsck.fat`: `182 files, 33986/65398 clusters`; `e2fsck`: `35019/188416 files, 472138/752640 blocks`; rootfs `2.8G`, `1.7G` used `63%`, `1,070,505,984` B / `1021M` avail; `/boot` `128M` `defaults,ro`, `62M` avail, `/boot/CP2AA-RELEASE.txt` `OPi-CP2AA v0.8.3 Production Appliance ROM`, `uInitrd` `13,768,200` B, `cp2aa-mode.txt`=`carplay` `282` B.
    - Image/QEMU/perms checks: `cp2aa-daemon 0.8.3`, `cp2aa-ctl 0.8.3`, `deno 2.9.8`, `yt-dlp 2026.10.26`, `ffmpeg 5.1.9-0+deb12u1`, `/etc` `755`, `/usr/local/sbin` `755`, `/etc/systemd/network` `755`, `/etc/bluetooth` `555`, `/etc/cp2aa/aa` `755`, `Privacy = off`, `Class = 0x260420` (`ControllerMode = bredr`, `--noplugin=sap,vcp,mcp,bap,hostname`, `cp2aa-bt-init` `sleep 1.5` + `br-pan` MAC sync + `class 4 32` + `hciconfig hci0 class 0x260420 piscan`), `05-eth0.network` (`! -e 20-eth0.network`), `24-br-pan.{netdev,network}` (`MTUBytes=1440`), `25-bnep.network`, `cp2aa-wifi-band status` `{"band":"5g","channel":149,"ssid":"OPi-CP2AA"}`, `cp2aa-wifi-mode status` AP + bridged `br-pan`, `hosts: files dns`, `NODE_ABSENT_OK`, AA certs `headunit.crt` (`644`, `1,159` B, `85b5043a09b1ba9464f745e6917bdbaa2bc582fe48cb727a7787c1a832a773e4`) & `headunit.key` (`600`, `1,675` B, `9e837a172a1eef5b05cda9df9d086753639648a17f76c2c939bcbd094aa972f2`).
- **`v0.8.2` Live MG3 SD Forensics & Root-Cause Fixes (`dist/MG3-logs/20261120-sd-v082/` — [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261120-sd-v082/FORENSIC_FACTS.md), [`ANALYSIS.md`](./dist/MG3-logs/20261120-sd-v082/ANALYSIS.md)):**
  - Verified across 3 boots (`27002340-...`, `80813f73-...`, `1de63997-...`) that `v0.8.2` eliminated cold-boot `USB0 recovery` (`0` occurrences, `4.298–4.366 s` CarPlay bring-up, `0` USBMON errors on Boot 1/3, `5 GHz ch 149` peak `22.17 fps`), and resolved all three field regressions discovered in the logs (`Issue #1` `Network1 NAP` `-EIO` + backoff wipe, `Issue #2` `+36–81 s` restart BT reconnect, `Issue #3` `100–187 ms` `HID -> CH_INPUT` touch stalls):
    1. **Dual-Direction BT PAN (`PANU` + `NAP`), Clean BlueZ Init & HUD/Selftest Telemetry (`bt_wireless.rs`, `runner.rs`, `carplay.rs`, `hud.rs`, `os-image/`, `customize-image.sh`):** Normalized overlay dir modes to `0755` (`/etc/bluetooth` `0555`), added `Privacy = off` + `--noplugin=sap,vcp,mcp,bap,hostname`, and had `cp2aa-bt-init` settle `sleep 1.5` after `bluetoothd`/`hci0` while syncing `br-pan` MAC to `hci0` (`0x260420` `class 4 32` kept exact); added `24-br-pan.{netdev,network}` (`MTUBytes=1440`) alongside `25-bnep.network` + `05-eth0.network` + `NetworkServer1.Register("panu", "br-pan")`; separated passive `nudge_bt_pan()` (`carplay.rs`, without wiping `nap_backoff`) from manual `Retry BT Net`, surfaced `bt_pan_last_error` ahead of `yt_error` (`youtube_empty_subtext`) with OPPO/ColorOS guidance, and expanded `cp2aa-selftest` (`bnep`/`rfcomm`/`bluetooth` `lsmod`, `hciconfig -a`, `bluetoothctl`, `journalctl -b -u bluetooth -n 80`).
    2. **Fast `0x111F` Car-Restart BT Reconnect (`bt_wireless.rs`):** Targeted phone `HFP_AG_UUID` (`0000111f`) first in `call_connect_profile_with_timeout` (with `HFP_HF_UUID` fallback on `NotAvailable` and exact `zbus::Error` logging, `BT_HFP_CONNECT_TIMEOUT = 6s`), replaced the `5 s` loop tick with `next_due_after` `sleep_until` timing, tightened `BT_HFP_OFFLINE_SCHEDULE_SECS` to `[3, 3, 4, 5, 5, 8, 10, 15, 20, 30]`, logged every retry cleanly, and preserved backoff across transient ACL flicker via `sync_hfp_offline_backoff_with_link` (clearing only on HFP SLC / AA active).
    3. **Instant `CH_INPUT` Wakeup, Lossless Input Queue & Thread Relief (`ring.rs`, `client.rs`, `carplay.rs`, `runner.rs`, `hud.rs`, `web.rs`):** Wired `EventState::push_input` -> `ring.wake()` + `VideoRing::wait_pop_or_wake` and double `dispatch_car_inputs` calls per frame so HID inputs never sleep up to `200 ms`; split `ActiveSessionTx { wake_tx, input_tx }` so `CH_INPUT` touches never share `try_send` with `ConnMsg::Rx` bursts; cached `AaIdentity` in `AaBridgeHandle::status()` (`refresh_cert_status()` called in `web.rs` `aa_cert_upload`); moved `CycleDisplayPreset` `cfg.save()` onto `cp2aa-cfg-save`; removed redundant `pending_video_config` on unchanged `forceKeyFrame`; updated embedded UI strings (`web.rs`, `index.html`, `docs/`) to `v0.8.3`.
    4. **Smart YouTube PAN Wait, HTTP `Date` Sync & `ExtractedMedia` Cache (`youtube.rs`, `cp2aa-wifi-mode`):** Detected bridged `br-pan` routes; fast-bailed offline waits at `1.2 s` without active PAN carrier (extending to `5.5 s` for DHCP); added one-shot HTTP `Date:` clock sync, bounded `ExtractedMedia` LRU cache, and `ffmpeg -rw_timeout 15000000`.
- **Superseded Cleanup & Preserved Assets:** Cleaned superseded `dist/OPi-CP2AA-v0.8.2-orangepizero2.img.xz*`, `dist/cp2aa-daemon-v0.8.2`, `dist/cp2aa-ctl-v0.8.2`; preserved `v0.6.1`, `v0.7.0`, `v0.5.7`, `cp2aa-companion-v0.7.0.apk`, `dist/aa-cert/*`, `dist/MG3-logs/**`, and `E:`/`Harddisk1`.

---

## Previous continuation: OPi-CP2AA v0.8.2 — `5 GHz ch 149` Default AA, MG->Main Home, Reliable `0x260420` BT PAN (`Retry BT Net`), `-1.8 s` Cold Boot & `-0.9 s` Wireless AA (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-20)

- **Branches:** `main` (`v0.8.2`, pending final commit; prior `v0.8.1` `446937f`), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Docker Gate (`opi-cp2aa-cross:latest`):**
  - `cargo fmt --all -- --check`: passed (`0` diffs); `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `209 passed; 0 failed`** (`aa_sink` `30`, `bridge_core` `11`, `carplay_target` `119`, `cp2aa_daemon` lib `47` + bin `2`).
  - `cargo test -p cp2aa-daemon hud::tests -- --nocapture`: **`9 passed; 0 failed`**, `0` OpenH264 warnings.
  - `cargo metadata --locked`: `251` pkgs, `0` GPL/AGPL crates.
- **ARM64 Release ELFs (`aarch64-unknown-linux-gnu.2.36`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.8.2` (`7,365,976` B): SHA-256 `67a342548911885e5b59a8248277ee77b423567c25d466b050c4873d362a72b1`
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.8.2` (`707,768` B): SHA-256 `0ca85e728be1c752f1bb5876c5b0f7d00c0bc8210a5bfcce896b1dc9f0177a33`
- **Armbian `v0.8.2` ROM (`opi-cp2aa-armbian:build-v0.3.0`, Armbian `6.12.58-current-sunxi64`, `3072 MiB`):**
  - `dist/OPi-CP2AA-v0.8.2-orangepizero2.img.xz` (`595,046,556` B): SHA-256 `0f1a23ea35c5962b04b4fbc88b88cd16804bed3c48037a8278d00ba37f0ffe1f` (`sha256sum -c`: `OK`)
  - **`/work/scripts/verify-rom.sh /tmp/verify082.img /work 0.8.2`: `PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`**
    - Details: `fsck.fat`: `182 files, 33986/65398 clusters`; `e2fsck`: `35017/188416 files, 472126/752640 blocks`; rootfs `2.8G`, `1.7G` used `63%`, `1,070,555,136` B / `1021M` avail; `/boot` `128M` `defaults,ro`, `62M` avail, `uInitrd` `13,768,569` B, `cp2aa-mode.txt`=`carplay` `282` B.
    - Image/QEMU checks: `cp2aa-daemon 0.8.2`, `deno 2.9.8`, `yt-dlp 2026.10.26`, `ffmpeg 5.1.9-0+deb12u1`, `Class = 0x260420` (`ControllerMode = bredr`, `cp2aa-bt-init` `class 4 32` + `hciconfig hci0 class 0x260420 piscan`, no `power off`), `cp2aa-wifi-band status` `{"band":"5g","channel":149,"ssid":"OPi-CP2AA"}`, `cp2aa-wifi-mode status` `{"mode":"ap","ssid":"OPi-CP2AA","ip":"","bnep_up":false,"bnep_ip":"","online":false,"route_dev":""}`, `20-eth0.network` `Name=end0 eth0`, `25-bnep.network` `MTUBytes=1440`, `10-cp2aa.conf` `FallbackDNS=1.1.1.1 8.8.8.8`, `hosts: files dns`, `NODE_ABSENT_OK`, AA certs `headunit.crt` (`1,159` B, `85b5043a09b1ba9464f745e6917bdbaa2bc582fe48cb727a7787c1a832a773e4`) & `headunit.key` (`1,675` B, `9e837a172a1eef5b05cda9df9d086753639648a17f76c2c939bcbd094aa972f2`).
- **`v0.8.1` Live MG3 SD Forensics & Fixes (`dist/MG3-logs/20261120-sd-v081/` — [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261120-sd-v081/FORENSIC_FACTS.md), [`ANALYSIS.md`](./dist/MG3-logs/20261120-sd-v081/ANALYSIS.md)):**
  - Verified `v0.8.1` (`Boot 6f929cc1...`, `403.158 s`) achieved end-to-end Wireless AA `:5288` (`ControllerMode = bredr`, `Trusted=true`, `HFP_HF` `496 ms` SLC, `6.522 s` -> `live H.264`, `0` `Connection timed out (110)` errors, `24->16 kHz` Car Mic, `4×` Car-icon Exits <-> `4×` `[ ◀ Android Auto ]` returns, `4,200+` frames peak `26.24 fps` on `2.4G` ch `6`, `42,000+` audio RTP pkts, `0 ERROR`s, `0` USBMON faults), and implemented all `v0.8.2` root-cause & `P0–P3` fixes:
    1. **MG Logo -> OPi Main Home & HUD Fixes (`carplay.rs`, `hud.rs`, `web.rs`, `index.html`):** Switched `take_exited_to_native()` to `open_home()` (`HudPage::Main`), gated `YoutubeView::Overlay` (`Now Playing`) cleanly on `yt_active || yt_loading` even with `yt_error.is_some()`, added `Retry BT Net` (`POST /api/bt/pan-retry`), cached `QrCode` rendering, gated idle standby H.264 re-encodes, expanded chip hitboxes, and preserved `yt_query` on online transition.
    2. **`5 GHz (ch 149)` Default AP, Reliable `NAP` PAN & `-0.9 s` `:5288` Wakeup (`wlan0.conf`, `cp2aa-wifi-band`, `main.conf`, `cp2aa-bt-init`, `bt_wireless.rs`, `runner.rs`):** Moved default AP from `2.4 GHz` to `5 GHz ch 149` (isolating AA from single-antenna `UWE5622` `2.4 GHz` BT); updated `Class = 0x260420` without `power off` bounce; gated `NAP` on `!aa_handover_active` (`5s -> 10s -> 15s`, `bt_pan_last_error`, `bt_notify` `tokio::select!`, `25-bnep.network` `MTUBytes=1440`); replaced `800 ms` `NoPhone` sleep / `250 ms` TCP accept poll with `Condvar` + `50 ms` poll + `SO_RCVBUF`/`SO_KEEPALIVE`. *(Phone BT tip: enable both Bluetooth Tethering & "Allow internet access", and Forget + re-pair `OPi-CP2AA` if upgrading from `0x240420`.)*
    3. **YouTube Auto-PAN, Non-Blocking Thumbnails & IPv4 `-4` (`youtube.rs`):** Auto-triggers BT PAN + `3.5 s` online wait (`warn!` on offline abort), returns text search before asynchronous `thumb_seq` thumbnail decoding, uses `-4` / `--force-ipv4` on IPv4-only `bnep*`, caps fallback `yt-dlp` at `30 s` and `bnep*` transcode at `520k`/`650k`, and clears `audio_ring` on pause/stop/seek.
    4. **`-1.8 s` Cold-Boot USB0 Fix & OS/Net Hygiene (`role.rs`, `bringup.rs`, `cp2aa-data.service`, `20-eth0.network`, `10-cp2aa.conf`, `cp2aa-wifi-mode`, `cp2aa-selftest`):** `needs_host_recovery` triggers only on `1-1` or `a_*`/`host` mode (ignoring cold-boot `USB-HOST=1`); dropped `systemd-udev-settle` from `cp2aa-data.service`; matched `Name=end0 eth0`; set IPv4 `FallbackDNS=1.1.1.1 8.8.8.8`.
- **Superseded Cleanup & Preserved Assets:** Cleaned superseded `dist/OPi-CP2AA-v0.8.1-orangepizero2.img.xz*`, `dist/cp2aa-daemon-v0.8.1`, `dist/cp2aa-ctl-v0.8.1`; preserved `v0.6.1`, `v0.7.0`, `v0.5.7`, `cp2aa-companion-v0.7.0.apk`, `dist/aa-cert/*`, `dist/MG3-logs/**`, and `E:`/`Harddisk1`.

---

## Previous continuation: OPi-CP2AA v0.8.1 — Classic Car BT (`0x240420` / `HFP_HF` `0x111E` / `bredr`), Clean PAN Paging, `Deno` YouTube & Cold-Boot USB0 Speed Fix (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-20)

- **Branches:** `main` (`v0.8.1`, pending final commit), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Docker Gate (`opi-cp2aa-cross:latest`):**
  - `cargo fmt --all -- --check`: passed (`0` diffs); `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `200 passed; 0 failed; 0 ignored`** (`aa-sink` `28`, `bridge-core` `11`, `carplay-target` `119`, `cp2aa-daemon` lib `40` + bin `2`, `cp2aa-ctl` `0`, doc-tests `0`).
  - `cargo test -p cp2aa-daemon hud::tests -- --nocapture`: **`8 passed; 0 failed`**, `0` OpenH264 `ParamValidation` warnings.
  - `cargo metadata --locked --format-version=1`: `251` packages, `BAD_GPL: []` (`0` GPL/AGPL crates); CRLF scan: `0` hits; restricted-term scan: `0` hits.
- **ARM64 Release ELFs (`cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.36 -p cp2aa-daemon`):**
  - `dist/cp2aa-daemon` == `dist/cp2aa-daemon-v0.8.1` (`7,329,888 B`, `cp2aa-daemon 0.8.1`): SHA-256 `b4485e9bde2508cfddcab8de9cc75b85ae9babc7f1e30f4de1a7d2080b4f65a9`
  - `dist/cp2aa-ctl` == `dist/cp2aa-ctl-v0.8.1` (`707,768 B`): SHA-256 `d55626fd83898c74140b62330b3a0783f9c35088c2baf2faf35035532ff1ee2f`
- **Armbian `v0.8.1` ROM (`opi-cp2aa-armbian:build-v0.3.0`):**
  - `dist/OPi-CP2AA-v0.8.1-orangepizero2.img.xz` (`596,462,648 B`, `.sha256` `104 B`): SHA-256 `1e768b47ab03eb89272267de22e88b85f8965e1f04c3e6202cb1d16a0ffcbf52` (`sha256sum -c`: `OK`)
  - **`scripts/verify-rom.sh 0.8.1`: `PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`**
    - Details: `fsck.fat 4.2` (`182` files `33986/65398` clusters), `e2fsck 1.47.0` (`35017/188416` files `472115/752640` blocks), rootfs `2.8G` / `1.7G` used / `1022M` avail (`63%`), `uInitrd` `85693` blocks (`busybox` + `grep` + `overlay.ko`), `rootdev=UUID=d3b8572f-12f7-4c1a-b8fa-6e4fb1d851ed`, `/boot` `vfat defaults,ro 0 0`, `/etc/nsswitch.conf` `hosts:          files dns` + offline QEMU `getaddrinfo` passes cleanly (`gaierror -2/-3`, `0` `EBUSY`), `/etc/bluetooth/main.conf` (`Class = 0x240420`, `ControllerMode = bredr`), `cp2aa-bt-init.service` (`After=bluetooth.service aw859a-bluetooth.service`), `cp2aa-bt-init` (`btmgmt --index 0 class 4 32`), `cp2aa-bt.conf` (`rfcomm`/`bnep`), `NODE_ABSENT_OK`; QEMU chroot verified `cp2aa-daemon 0.8.1`, `deno 2.9.8` (`v8 15.0.245.2-rusty`, `typescript 6.0.3`), `yt-dlp 2026.10.26`, `ffmpeg version 5.1.9-0+deb12u1`.
- **`v0.8.0` Live SD Forensics & Root-Cause Fixes (`dist/MG3-logs/20261120-sd-v080/` — [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261120-sd-v080/FORENSIC_FACTS.md), [`ANALYSIS.md`](./dist/MG3-logs/20261120-sd-v080/ANALYSIS.md)):**
  - Verified `v0.8.0` CarPlay (`1024x600` in `+1.925 s`, `0` USBMON errors), `/boot ro` (`0` `FSCK*.REC`), `overlayroot=tmpfs`, `/data`, wired AA (`OPPO CPH2765`), and Car-icon/`[ ◀ Android Auto ]` switching all succeeded, and fixed all remaining `v0.8.0` field defects:
    1. **Classic Car BT (`0x240420`), `HFP_HF` (`0x111E`) & Service Ordering:** `main.conf` switched `0x240408` -> `0x240420` (`AUDIO_VIDEO_CAR_AUDIO`) + `ControllerMode = bredr`; `cp2aa-bt-init.service` ordered `After=bluetooth.service aw859a-bluetooth.service` + `cp2aa-bt.conf` (`rfcomm`/`bnep`) + `cp2aa-bt-init` enforcing `btmgmt --index 0 class 4 32` once `hci0` attaches; `bt_wireless.rs` replaced `HFP_AG_UUID` (`0x111F`) with `HFP_HF_UUID` (`0x111E`, `HfpHfClient` AT SLC), added `PublicBrowseRoot` (`0x1002`) + RFCOMM descriptor (`0x0009`) to `AA_SDP_RECORD`, auto-trusted `paired && !trusted`, removed `ConnectProfile(AA_WIRELESS_UUID)`, gated `Network1.Connect("nap")` strictly on `Connected=true && has_nap` (`12 s` timeout), and kept offline `HFP_HF` pocket reconnect (`!any_connected && !hfp_active`) without paging offline `NAP`. *(**1-Time Phone Upgrade Step:** previously paired Android phones must **Forget / Unpair `OPi-CP2AA`** once so Android clears cached `0x240408` Headphones / `0x111F` SDP state before re-pairing as a Car.)*
    2. **YouTube Offline DNS (`[Errno 16]`), Fast-Fail & `Deno` JS Runtime:** Trimmed missing `mymachines`/`myhostname` from `/etc/nsswitch.conf` (`hosts:          files dns`), replaced unsupported Bookworm `node 18.20.4` (`< 22.0.0`) with static ARM64 **Deno `2.9.8`** (`/usr/local/bin/deno`, `youtube.rs` `--js-runtimes deno:/usr/local/bin/deno`), added offline route fast-fail (`"No internet — turn on Bluetooth Tethering on phone"`), and logged InnerTube `curl` errors at `tracing::warn!`.
    3. **Zero Cold-Boot USB0 Recovery Overhead (`role.rs`):** `role::needs_host_recovery` skips idle `b_peripheral`/`b_idle` (triggering only on `USB-HOST=1`, `/sys/bus/usb/devices/1-1`, or `a_*`/`host` mode), removing the `~1.8 s` `recover_lingering_host()` delay on clean cold boots.
- **Superseded Cleanup & Preserved Assets:** Removed `dist/OPi-CP2AA-v0.8.0-orangepizero2.img.xz*`, `dist/cp2aa-daemon-v0.8.0`, `dist/cp2aa-ctl-v0.8.0`, and `dist/cp2aa-daemon-v0.6.0`; preserved `release/v0.6` (`OPi-CP2AA-v0.6.1`, `431,131,816 B`), `release/v0.7` (`OPi-CP2AA-v0.7.0`, `434,389,916 B`), `dist/cp2aa-companion-v0.7.0.apk` (`16,808,434 B`), `dist/cp2aa-daemon-v0.{5.7,6.1,7.0}`, `dist/cp2aa-ctl-v0.{6.1,7.0}`, `dist/aa-cert/headunit.{crt,key}`, `dist/MG3-logs/**`, and SD card `E:` / `Harddisk1` untouched.

---

## Previous continuation: OPi-CP2AA v0.8.0 — Zero-App Wireless AA, BT PAN Tethering (`bnep0`), Built-in YouTube Engine, Thai/EN HUD & Web Remote (`main`, `AUTO_STEP_SCHEMA = 56`) (2026-11-20)

- **Branches:** `main` (`v0.8.0`, pending final commit), `release/v0.7` (`60a2677`, `v0.7.0`), `release/v0.6` (`bae1630`, `v0.6.1`).
- **Rust Docker Gate (`opi-cp2aa-cross:latest`):**
  - `cargo fmt --all -- --check`: passed (`0` diffs); `cargo clippy --workspace --all-targets -- -D warnings`: passed (`0` warnings).
  - **`cargo test --workspace`: `196 passed; 0 failed; 0 ignored`** (`aa-sink` `26`, `bridge-core` `11`, `carplay-target` `119`, `cp2aa-daemon` lib `38` + bin `2`, `cp2aa-ctl` `0`, doc-tests `0`).
  - `cargo test -p cp2aa-daemon hud::tests -- --nocapture`: **`8 passed; 0 failed`**, `0` OpenH264 `ParamValidation` warnings.
  - `cargo metadata --locked --format-version=1`: `251` packages, `BAD_GPL: []` (`0` GPL/AGPL crates); restricted-term scan (`137` files): `0` hits; CRLF scan: `0` hits.
- **ARM64 Release ELFs (`cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.36 -p cp2aa-daemon`):**
  - `dist/cp2aa-daemon` == `dist/cp2aa-daemon-v0.8.0` (`7,307,248 B`, `cp2aa-daemon 0.8.0`): SHA-256 `156f9cf3f762c5fea5fcb371e25f2625b042f64769d7adf96daf76711e09b0ac`
  - `dist/cp2aa-ctl` == `dist/cp2aa-ctl-v0.8.0` (`707,680 B`): SHA-256 `d405eeab206863d5952173f44c4fd81b95a024ed4ef6ded6ef6d7fdeba4cac6e`
- **Armbian `v0.8.0` ROM (`opi-cp2aa-armbian:build-v0.3.0`):**
  - `dist/OPi-CP2AA-v0.8.0-orangepizero2.img.xz` (`575,848,360 B` / `549.18 MiB`, `.sha256` `104 B`): SHA-256 `3cc32269b3cbe19123c6c3906bbfcaabd8261337f47cfb476ff223fd95b6a027` (`sha256sum -c`: `OK`)
  - **`scripts/verify-rom.sh 0.8.0`: `PASS: image partitions, binaries, test profile, persistent-log startup, Wi-Fi/UAC1 modules and boot files`**
    - Details: `fsck.fat 4.2` (`182` files `33988/65398` clusters), `e2fsck 1.47.0` (`35598/188416` files `463932/752640` blocks), rootfs `2.8G` total / `1.7G` used / `1.1G` avail (`62%`), `uInitrd` `85693` blocks (`busybox` + `grep` + `overlay.ko`), `rootdev=UUID=1c464e17-f741-4aa6-9dcf-7b03cc357577`, `/boot` `vfat defaults,ro 0 0`, `/etc/resolv.conf -> /run/systemd/resolve/resolv.conf`, `/etc/cp2aa/aa/headunit.{crt,key}` (`644`/`600`), zero `cp2aa-companion.apk`; QEMU chroot verified `cp2aa-daemon 0.8.0`, `yt-dlp 2026.10.26` (`3,073,072 B`), `node v18.20.4`, `ffmpeg version 5.1.9-0+deb12u1`.
- **What `v0.8.0` Implements (`AUTO_STEP_SCHEMA = 56`, Zero Companion App):**
  1. **Zero-App BT Tethering (`bnep0`) & Wireless AA (`aa-sink::bt_wireless`, `os-image/`):** Independent `5 s` BlueZ `Network1.Connect("nap")` loop (`15s -> 30s -> 60s` backoff) + `25-bnep.network` (`RouteMetric=200`) + `systemd-resolved` (`10-cp2aa.conf`, `DNSStubListener=no`), suppressing AA RFCOMM `ConnectProfile` polls while `streaming || session_connected || aa_active`, plus optional `cp2aa-wifi-mode` Hotspot Client mode (`wpa_supplicant` + `05-wlan0-sta.network`, `RouteMetric=100`).
  2. **Built-in Board-Native YouTube Engine (`crates/cp2aa-daemon/src/youtube.rs`, `bridge-core/ring.rs`, `zune-jpeg`):** InnerTube `youtubei/v1/search` (+ `yt-dlp --js-runtimes node` fallback), `144×81` JPEG thumbnails (`zune-jpeg`), `format_id == "18"` (`360p` Baseline `-c:v copy` zero-copy over `bnep0` / `Auto` / `Smooth360p`) or real-time `libx264` Baseline `480p`, pure-Rust FLV/AVCC demuxer (`VideoSource::Youtube` + `48 kHz` PCM Unix socket), atomic IDR `5 s` overlay <-> fullscreen switching (`HoldOverlay` / `hold_overlay()` preventing expired timer hijacks), and AA `CH_MEDIA_AUDIO` suppression (`PauseMediaAudio` + `SetYoutubeAudioActive`).
  3. **Native Car-Icon Exit <-> Translucent Bubble & Thai HUD/Web Remote (`session.rs`, `runner.rs`, `carplay.rs`, `hud.rs`, `web.rs`, `index.html`):** Zero corner/edge gesture interception during `aa_streaming`; AA Car/Exit (`VIDEO_FOCUS_NATIVE`) transitions to `native_paused` and opens the `800×480` YouTube HUD (`Roboto` + `NotoSansThai` `OFL-1.1`), while a floating translucent **`[ ◀ Android Auto ]`** pill resumes `VIDEO_FOCUS_PROJECTED` (`HudAction::YoutubeHoldOverlay` + `SetVideoFocus`), alongside the browser-ready `/api/youtube/*` & `/api/wifi/mode` Web Remote (`http://192.168.50.1/`).
  4. **Preserved `v0.6.1`/`v0.7.0` Reliability Fixes:** `/boot` `defaults,ro 0 0`, masked Armbian writers, `busybox` + `overlay` in `uInitrd`, Avahi `allow-interfaces=wlan0,br-dev`, `SoftUsbReset` Hi-Z/`usb1-port1` recovery, and `FIXED_IMAGE_SIZE=3072` (`256 MiB` fresh `/data`).
- **Preserved Releases & Assets:** `dist/OPi-CP2AA-v0.6.1-orangepizero2.img.xz` (`431,131,816 B`), `dist/OPi-CP2AA-v0.7.0-orangepizero2.img.xz` (`434,389,916 B`), `dist/cp2aa-companion-v0.7.0.apk` (`16,808,434 B`), `dist/cp2aa-daemon-v0.{5.7,6.1,7.0}`, `dist/aa-cert/headunit.{crt,key}`, and SD card `E:` / `Harddisk1` untouched.

---

## Previous continuation: Dual Releases v0.6.1 (`release/v0.6`) & v0.7.0 (`main`) — `v0.6.0` SD Forensics Root-Cause Fixes (`AUTO_STEP_SCHEMA = 56`) (2026-11-20)

- **`v0.6.0` Live SD Forensics (`dist/MG3-logs/20261120-sd-v060/` — [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261120-sd-v060/FORENSIC_FACTS.md), [`ANALYSIS.md`](./dist/MG3-logs/20261120-sd-v060/ANALYSIS.md)):**
  - Verified across 4 cold-boot CarPlay bring-ups (`4.33–4.75 s`, `P0` locked `schema=56`, `0` `-2` triggers in `CP2AA-USBMON.log`, `99.66 s` Boot 2, `14/14` HUD touches), and isolated/fixed all root defects across **both** `v0.6.1` (`release/v0.6` `bae1630`) and `v0.7.0` (`main` `a038208`):
    1. **`/boot` RO & Truncated `armbianEnv.txt` Fix:** `/boot` mounted `defaults,ro 0 0` via `pre_umount_final_image__cp2aa_patch_fstab()` (`os-image/config/userpatches/config-opi-cp2aa.conf`), `armbian-firstrun`, `armbian-firstrun-config`, and `armbian-hardware-optimize` disabled and masked, non-empty OpenSSH host keys ensured via `ssh-keygen -A`, and `-s` validation added in `cp2aa-data-init`.
    2. **`overlayroot=tmpfs` & Initrd Fix:** Added `busybox` + `BUSYBOX=y` (`conf.d/cp2aa-busybox`) + `overlay` (`modules`) into regenerated `uInitrd`, removed `/var/log/journal` + `/var/log.hdd` (plus `/data/bluetooth` bind mount on `v0.7.0`).
    3. **`SoftUsbReset` Host Recovery:** `bringup.rs`/`role.rs`/`carplay.rs`/`cp2aa-daemon.rs` + `TimeoutStopSec=5` clear lingering `usb1-port1` / MUSB `b_peripheral` state via a `1500 ms` Hi-Z dwell (`0 ms` cold-boot overhead).
    4. **Standby HUD Idle CPU & Warnings:** Switched OpenH264 to `UsageType::CameraVideoRealTime` (`0` ParamValidation warnings), minute-precision `format_uptime` + `HudRenderSig` dirty gating, `IDLE_FRAME_INTERVAL = 1000 ms`, and `PERIODIC_IDR_INTERVAL = 5 s` (`hud.rs`).
    5. **Non-Destructive `forceKeyFrame` IDR Wake:** Added `Client::take_force_keyframe_request()` (`client.rs`) -> `hud_h.request_idr_only()` (`carplay.rs`) without flushing `VideoRing` or disrupting live AA streaming.
    6. **Persistent Avahi `usb0` Isolation:** Baked `allow-interfaces=wlan0,br-dev` into `/etc/avahi/avahi-daemon.conf` (and early return in `netif.rs`).
    7. **AA `waiting_for_cert` Guards & Media/BT Hardening:** HUD `"AA CERT MISSING"` badge/toast, Web UI `400` guard (`web.rs`), `runner.rs` command drain, conditional `dist/aa-cert` bundling (`etc/cp2aa/aa`), plus `v0.7.0` `bt_wireless` backoff and `cast.rs`/`runner.rs` `AudioRing` isolation.
- **Verified `v0.7.0` (`main` `a038208` + Android Companion + `OPi-CP2AA-v0.7.0-orangepizero2.img.xz`):**
  - Rust Docker gate: `cargo fmt --all -- --check` + `cargo clippy --workspace --all-targets -- -D warnings` clean (`0` warnings); **`187/187` workspace tests pass** (`aa-sink` 22, `bridge-core` 11, `carplay-target` 119, `cp2aa-daemon` lib 33 + bin 2, `cp2aa-ctl` 0, doc-tests 0); `cargo metadata --locked` = `249` pkgs (`0` GPL/AGPL); `hud::tests` (`6/6`) = `0` OpenH264 warnings.
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.7.0` (`6,986,432 B` stripped ARM64): SHA-256 `dd4e7bcaf71228e42d16f3d12453ea4240ec14518e1d57056acc574508086d01`
  - `dist/cp2aa-ctl` & `dist/cp2aa-ctl-v0.7.0` (`707,680 B` stripped ARM64): SHA-256 `c5f031dfec726fe00ef29b4df9dbc449184e421260132a606d34f67dd56cee13`
  - `dist/cp2aa-companion-v0.7.0.apk` == `dist/cp2aa-companion.apk` (`16,808,434 B`, `apksigner verify` v2 `Verifies`, `14/14` unit tests `testDebugUnitTest`): SHA-256 `d1454fb2da934d37b78291bf56226b888c88697ed4c079a16bb443b54c921fdf`
  - `dist/OPi-CP2AA-v0.7.0-orangepizero2.img.xz` (`434,389,916 B` / `414.27 MiB`): SHA-256 `b7d508edcfa69704fba7a062fb2acd2b9be62b1fcc0dd18be17814da3775d5a2`
  - **`scripts/verify-rom.sh /tmp/verify070.img /work 0.7.0`: `PASS`** (`fsck.fat` 182 files, `e2fsck` 31081/122640 files, `521M` rootfs avail (`72%`), `uInitrd` `85693` blocks with `busybox`/`grep`/`overlay.ko` + `qemu` chroot checks, `/boot ro 0 0`, masked Armbian services, non-empty SSH keys, Avahi, `/data/bluetooth`, AA certs, Companion APK).
- **Verified `v0.6.1` (`release/v0.6` `bae1630` — Pure Phase 1 Fixed Release):**
  - Rust Docker gate: `cargo fmt --all -- --check` + `cargo clippy --workspace --all-targets -- -D warnings` clean (`0` warnings); **`172/172` workspace tests pass** (`aa-sink` 16, `bridge-core` 11, `carplay-target` 119, `cp2aa-daemon` lib 24 + bin 2, `cp2aa-ctl` 0, doc-tests 0); `cargo metadata --locked` = `204` pkgs (`0` GPL/AGPL, `0` `zbus`); `hud::tests` (`5/5`) = `0` OpenH264 warnings. *(Note: `defer_screen_until_ui` hit one transient mock-ordering failure during parallel `task-1660`, then passed cleanly in full `task-1671` run.)*
  - `dist/cp2aa-daemon-v0.6.1` (`5,665,184 B` stripped ARM64): SHA-256 `038e5bbd7a0e3a58898b4f9a59aaa7895759b3baa4e7ed020a72486cf54374f3`
  - `dist/cp2aa-ctl-v0.6.1` (`707,832 B` stripped ARM64): SHA-256 `d5dcf8b8601c03d7f4cd6e2b7da4c70104ed4c4c91c3981750ba959af4b4a52a`
  - `dist/OPi-CP2AA-v0.6.1-orangepizero2.img.xz` (`431,131,816 B` / `411.16 MiB`): SHA-256 `09c5500f6262fd8733415c7e2e4ba8f1e9f9e580ed3a6dff9331e13a9892b82c`
  - **`scripts/verify-rom.sh /tmp/verify061.img /work 0.6.1`: `PASS`** (`fsck.fat` 182 files, `e2fsck` 31074/122640 files, `538M` rootfs avail (`71%`), `uInitrd` `85693` blocks with `busybox`/`grep`/`overlay.ko` + `qemu` chroot checks, `/boot ro 0 0`, masked Armbian services, SSH keys, Avahi, AA certs, Phase 2 absent).
- **Preserved Assets (`dist/aa-cert/`, `dist/cp2aa-daemon-v0.5.7`, and SD card `E:` / `Harddisk1` untouched).**

---

## Previous continuation: Release v0.6.0 — OEM `800×480` Standby HUD, `usbmon` CPU/Flash-Wear Fixes, Dynamic HID Media Keys, Streamlined Web UI, OS Hygiene & Public OSS Repo (`AUTO_STEP_SCHEMA = 56`) (2026-11-19)

- **Built & Verified (`161/161` workspace tests: `aa-sink` `14`, `bridge-core` `11`, `carplay-target` `114`, `cp2aa-daemon` lib `20` + bin `2`; `cargo fmt --all -- --check` & `cargo clippy --workspace --all-targets -- -D warnings` clean; `cargo metadata --locked`: `204` packages, `0` GPL/AGPL crates; `aarch64-unknown-linux-gnu.2.36` stripped glibc-only NEEDED `[libm.so.6, libpthread.so.0, libc.so.6, ld-linux-aarch64.so.1]`):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.6.0` (`5,638,800 B`): SHA-256 `b4ba02ae75d69708deb2701a47729123d4ac0f39f9d3c98458f106909af4575c`
  - `dist/cp2aa-ctl` (`707,832 B`): SHA-256 `52115faba933b71f7946ae6c5905b80e0b3c786579f406f4ff8c62ac9578c10d`
  - `dist/OPi-CP2AA-v0.6.0-orangepizero2.img.xz` (`429,989,188 B` / `410.07 MiB`, Armbian `25.11.0-trunk` Bookworm minimal `6.12.58-current-sunxi64`, `.sha256` `104 B`): SHA-256 `6638698d56ade2eb5bd3349338429c8ec59cea86ec435097e9e8b357eb31975a`
  - **`scripts/verify-rom.sh`: `PASS`** (`fsck.fat` `182` files `33714/65398` clusters; `e2fsck` `31056/122640` files `338777/490496` blocks; rootfs `539M` avail; `qemu-aarch64-static` printed `cp2aa-daemon 0.6.0`; exact `cp2aa-daemon` / `cp2aa-ctl` SHA-256 match inside ROM).
  - Local `dist/aa-cert/headunit.{crt,key}` (`1,159 B` `85b5043a...` / `1,675 B` `9e837a17...`) preserved untouched and excluded by `.gitignore`.
- **`v0.5.7` Hardware Validation (`dist/MG3-logs/20261119-sd-v057/` — see [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261119-sd-v057/FORENSIC_FACTS.md) and [`ANALYSIS.md`](./dist/MG3-logs/20261119-sd-v057/ANALYSIS.md)):**
  - Continuous **`1,199.994 s` (`20.0 min`, `Streaming 1,195.224 s`)** on MG3 (`AS22`) + `OPPO Find N6` until car ignition cut: **`0` `WARN`s, `0` `ERROR`s, `0` `Broken pipe`s, `0` USB `-71/-32/-108`/`Ii:1:002:1` faults** across `18,208` `USBMON` URB records, **`18,000` video frames** across `117` `forceKeyFrame`s, **`74,000` audio RTP pkts** + `3` mic swaps, **`240` touch edge events** (`120` taps / `57` drags), and seamless **`Take(1) -> Untake(2)+requestUI`** (`+56 ms` video recovery).
  - Proven remaining defect fixed in `v0.6.0`: `usb_diag.rs` called `libc::poll(20)` on `usbmon/1u` (`.poll = NULL` -> instant `POLLIN` spin pinning `~108.5%` of 1 core) and dumped 4×/s snapshots on benign `-2 ENOENT` completions (`364` spurious triggers).
- **What `v0.6.0` Implements (`AUTO_STEP_SCHEMA = 56` preserved):**
  1. **Zero-Spin `usbmon` & Wear-Safe Bounded Logging (`<= 16.2 MiB` on `/data/logs`):** Replaces `libc::poll(20)` with `20 ms` sleep on `WouldBlock`, filters benign `-2` (`ENOENT`) / `-115` (`EINPROGRESS`) completions (`usb_diag.rs`), sets `2 + 2 MiB` rolling caps across `CP2AA-DAEMON.log`, `CP2AA-CARPLAY.log`, `CP2AA-USB.log`, and `CP2AA-USBMON.log`, stops per-line `dir.sync_all()`, and uses buffered writers flushing urgent `ERROR` / disconnect snapshots (`log_store.rs`, `bringup.rs`, `logbus.rs`).
  2. **Interactive OEM `800×480` Standby HUD (`crates/cp2aa-daemon/src/hud.rs`, `carplay.rs`, `openh264` + `ab_glyph` + `qrcode`):** Live Day/Night theming (`CarInputEvent::NightMode`), toggleable `Wi-Fi` / `Web UI` QR card, **Connect Wireless**, **Display Preset** cycling (`800×480@30` -> `1280×720@30` -> `1280×720@60`, persisting `/data/config.json` + `SharedState::set_fps`), **System Health** -> 6-cell **System Diagnostics** (`Save Snapshot` / `Done`), 2-tap **Restart Bridge**, and `VideoRing::wait_pop` (`Condvar`) + `max_unacked: Some(4)`.
  3. **Dynamic USB HID Media Keys & `/info` Display Telemetry:** Logs `/info.displays` + raw `hidDescriptor` hex, dynamically parses Consumer (`0x0C`) / Telephony (`0x0B`) HID usages (`CarInputEvent::MediaKey` -> GAL `KeyEvent` tag `4`), cleans up `DeviceProfile`/`mDNS` comments, and adds multi-zone `/sys/class/thermal/thermal_zone*/temp` telemetry + `/data/ota/upload` startup cleanup (`client.rs`, `input.rs`, `proto.rs`, `session.rs`, `state.rs`, `diag.rs`).
  4. **Streamlined Web UI, OS Image Hygiene & Open-Source Repo:** Clean `v0.6.0` Web UI (`assets/index.html`, `web.rs`, collapsed `<details> Advanced & Protocol Diagnostics`), `dev`-only `ttyGS0` / `dnsmasq-cp2aa@br-dev` (eliminating `90 s` timeouts in `carplay` mode), `chmod 0644` systemd-networkd units, safe `Makefile` `clean`, `5 GHz`/`VHT` keys in `cp2aa-wifi-ap-pre`, `git init -b main` (clean `122` tracked-eligible files, `LICENSE-MIT`, `LICENSE-APACHE`, `.gitignore`, `.github/workflows/ci.yml`, `README.md`, `docs/{ARCHITECTURE,DEBUGGING_GUIDE,MG3_TESTING,PHASE2_ROADMAP}.md`).

---

## Previous continuation: Candidate v0.5.7 — Smooth `forceKeyFrame` Video, `Take`/`Untake` Screen Lifecycle, Nanosecond/Lift Touch, `VideoSource` Ring Isolation & Zero-Fork mDNS (`AUTO_STEP_SCHEMA = 56`) (2026-11-19)

- **Built & Verified (`143/143` workspace unit tests: `aa-sink` `12`, `bridge-core` `10`, `carplay-target` `107`, `cp2aa-daemon` `14`; `fmt --check` & `clippy --all-targets -D warnings` clean; `aarch64-unknown-linux-gnu.2.36` stripped):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.5.7` (`3,927,024 B`): SHA-256 `d50c6821be39c3186ac6a164fc95f22c2dc970cdd15500fc85bea973c135ebf5`
  - `dist/cp2aa-ctl` (`707,768 B`): SHA-256 `c8983bbb612b349218b64775ceaaf3ebbf00609169c17ff6449a23188f9efdff`
  - **Hardware tested on MG3 + OPPO Find N6 (`20.0 min` continuous drive, 0 errors) in `dist/MG3-logs/20261119-sd-v057/` (see [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261119-sd-v057/FORENSIC_FACTS.md) and [`ANALYSIS.md`](./dist/MG3-logs/20261119-sd-v057/ANALYSIS.md)).**

`v0.5.6` MG3 + OPPO Find N6 hardware test results (100% read-only SD dump in `dist/MG3-logs/20261119-sd-v056/`, raw tables in [`dist/MG3-logs/20261119-sd-v056/FORENSIC_FACTS.md`](./dist/MG3-logs/20261119-sd-v056/FORENSIC_FACTS.md), dual-evidence forensic analysis in [`dist/MG3-logs/20261119-sd-v056/ANALYSIS.md`](./dist/MG3-logs/20261119-sd-v056/ANALYSIS.md)):

- **What `v0.5.6` Proved Across 3 Fresh MG3 Car Boots (`956f6e24`, `705793da`, `06d9de74`; Binary SHA-256 `34c4b171...` Verified):**
  1. **`5.000 s` Cutoff Defeated 3/3 Boots (`AUTO-STEP LOCKED` `profile=0`):** Boot 1 locked `P0` (`schema=56 profile=0 locked=1`) at `+12.807 s`; active AirPlay `Streaming` lasted **`66.020 s`**, **`100.903 s`**, and **`50.343 s`** (`67.983 s`, `102.870 s`, `52.794 s` from `ep0 0x51`) with **0** hub/-71/-32/iAP2 errors across `10,314` Boot 3 URBs (`Reset1` only, `SET_NTB_INPUT_SIZE=12288`, `SYN+ACK` clamped `5/4086`), continuous `1532 B` (`1482 B` audio RTP, `AUDIO streamed 4000+2000`/`12000`/`6000`), `1 Hz /feedback`, and `eventPort` open to session end. Note `udev-builtin-kmod` bypassed `/run/modprobe.d/cp2aa-hold-ncm.conf` (`cdc_ncm` loaded `327–667 ms` before release), proving `old_scheme_first=Y` + `hub_quirks_minimal=true` + `ncm_ntb_iphone=true` (`12288/15224`) + keeping `usb0 DOWN` until post-iAP2 `setup_ncm_network()` + `on_syn` clamp broke the `5.000 s` cliff cleanly.
  2. **Four Root Causes Proven for Remaining Symptoms (`จอค้าง` / `มีจอดำบ้าง` / `touch screen ไม่ได้` / `สักพักจอหลุด` + CPU):**
     - **Video Freeze & Keepalive Starvation:** `AS22` sends periodic `forceKeyFrame` every `10.000 s` (`CARPLAY L4755..4761, 4959..4969, 5113..5118`). `v0.5.6` cleared `codec_sent=false` and dropped all P-frames (`39.93 s` Boot 3 wire silence after `Phase A` `>2800 B` -> `Phase B` `~6 Hz` `1026..1292 B` -> `ktime 26.83 s`, while `VideoRing.delivered` climbed to `653`/`1271`/`1426`) and gated `opcode=5` `KEEPALIVE_STATS_BODY` on `codec_sent`. Meanwhile `AaSession::request_keyframe()` triggers a `~560 ms` `NATIVE->PROJECTED` restart (`USB L23018-23019`), so invoking it every 10 s would blink black every 10 s.
     - **Black Screen & Identical Sub-Second Teardown:** `evaluate_change_modes` treated `changeModes(MainScreen Take(1))` like `Borrow(3)` and left stale `self.screen` open without `TEARDOWN type=110` (and coupled `MainAudio` to `!screen_to_car`), so `Untake(2)+requestUI` never re-ran `SETUP type=110`. At `usb 2-1` (`OPPO`) disconnect (`0` bus/VBUS errors), `spawn_test_pattern` (`MissedTickBehavior::Burst`, no `ticker.reset()`) dumped `47–48` frames in `~19 ms` (`dropped += 1380..1409`), hitting `74 B` TCP `RST` + `10.2–64.0 ms` sync `carplog()` `fsync` + `EPIPE` on stale `dataPort` -> RTSP session abort -> `car closed RTSP connection` -> `Broken pipe`.
     - **Touch Bugs:** Boot 1 delivered `36` `car touch` events (static `(731,444)` tap at `L4788` opened `speechRecognition`), but `aa-sink` sent `UNIX_EPOCH` **µs** (`now_us()`, `1000×` velocity compression) into nanosecond `InputReport.timestamp`, discarded lift `(x,y)` (`&[]`), double-scaled with a `margin_h` bug, stalled `eventPort` with per-touch `fsync`, and forwarded touches during `screen_borrowed`.
     - **CPU Overhead (`CP2AA-DIAG.txt`: `CPU: 2min 7.736s` over `1min 47s`):** `mdns.rs` `iface_ipv4` spawned `Command::new("ip")` at `25 Hz` (`~2,500+` forks) even after `172.20.10.1` stabilized.
- **What `v0.5.7` Fixes (`AUTO_STEP_SCHEMA = 56` preserved -> keeps `P0` locked):**
  1. **AirPlay Video/Control Resilience (`carplay-target/src/airplay/client.rs`):** Adds `is_screen_active()`, `pending_video_config`, `write_screen()`, and `EventState::{audio_deferred, screen_teardown_pending, unborrow_keyframe_pending}`. Periodic `forceKeyFrame` queues `pending_video_config` without clearing `codec_sent` or dropping P-frames; `Take(1)` queues `screen_teardown_pending` -> top of `maintain()` drops `self.screen`, sends `TEARDOWN type=110`, and keeps `MainAudio=1/1` decoupled via `!audio_deferred`; `Untake(2)`/`requestUI` reopens fresh `SETUP 110` + `needs_idr_prime`; `Unborrow(4)` queues `pending_video_config + needs_idr_prime`; `KEEPALIVE_STATS_BODY` gates on `screen.is_some()`; `BrokenPipe`/`ConnectionReset`/`ConnectionAborted` on `dataPort` clears only `self.screen`; hot-path `carplog()` converted to `carplog_deferred()`.
  2. **Zero-Fork mDNS & Clean NCM Deferral (`airplay/mdns.rs`, `bringup.rs`):** Replaces `Command::new("ip")` with `parse_proc_if_inet6_link_local` (`/proc/net/if_inet6`, `scope==0x20`, non-tentative) and `libc::getifaddrs`/`freeifaddrs` (`iface_ipv4`). Removes bypassed `NcmHoldGuard` (`modprobe -r` + `/run/modprobe.d` write) while retaining `cleanup_stale_ncm_hold_at`, `ensure_cdc_ncm_loaded()`, and post-auth `setup_ncm_network()` deferral.
  3. **Producer-Isolated `VideoRing` & Standby Recovery (`bridge-core/ring.rs`, `aa-sink/runner.rs`, `cp2aa-daemon.rs`):** Adds `VideoSource { TestPattern, AndroidAuto }`, atomic `set_active_source()` (flushes queue + clears `last_idr`), and `push_from()`. `spawn_test_pattern` uses `MissedTickBehavior::Skip` + `ticker.reset()` + `set_active_source(TestPattern)` on AA end.
  4. **Touch Nanoseconds, Lift Coords & Focus Gate (`bridge-core/input.rs`, `aa-sink/{session,runner}.rs`, `cp2aa-daemon/src/carplay.rs`):** Adds `InputMapper::{on_panel_touch, clear_active, active_pointers}`, `AaInputCmd::ClearTouch`, `monotonic_ns()` for `InputReport.timestamp` (preserving `now_us()` for `CH_MIC`), fixed `touch_dimensions()` + single rounded `scale_panel_coord` + `on_car_clear_touch()` + `CH_INPUT` open/keybinding/drop logging; `carplay.rs` runs `car.maintain()?` first, gates video/touch on `car.is_screen_active()`, releases pointers via `ClearTouchGuard`, and keeps `NightMode` active.

---

## Previous continuation: Candidate v0.5.6 — `0424:4501` Reflector Single-Reset (`old_scheme_first`), iPhone CDC-NCM NTB Caps (`12288/15224`) & Post-Auth `cdc_ncm` Deferral (`AUTO_STEP_SCHEMA = 56`) (2026-11-19)

- **Built & Verified (`133/133` workspace unit tests: `aa-sink` `10`, `bridge-core` `8`, `carplay-target` `101`, `cp2aa-daemon` `14`; `fmt --check` & `clippy --all-targets -D warnings` clean; `aarch64-unknown-linux-gnu.2.36` stripped):**
  - `dist/cp2aa-daemon` & `dist/cp2aa-daemon-v0.5.6` (`3,915,736 B`): SHA-256 `34c4b171a752e92f0d66a65c30c73deac24d97407b6e0892c356f38d8e97b203`
  - `dist/cp2aa-ctl` (`707,680 B`): SHA-256 `c217a49f8d8ad5dca646eb58eeeabff9558fe5515d415de06af925e8d5baee44`
  - **Hardware tested on MG3 + OPPO Find N6 in `dist/MG3-logs/20261119-sd-v056/` (see [`FORENSIC_FACTS.md`](./dist/MG3-logs/20261119-sd-v056/FORENSIC_FACTS.md) and [`ANALYSIS.md`](./dist/MG3-logs/20261119-sd-v056/ANALYSIS.md)).**

`v0.5.5` MG3 + OPPO Find N6 hardware test results (100% read-only SD dump in `dist/MG3-logs/20261119-sd-latest/`, raw tables in [`dist/MG3-logs/20261119-sd-latest/FORENSIC_FACTS.md`](./dist/MG3-logs/20261119-sd-latest/FORENSIC_FACTS.md), dual-evidence forensic analysis in [`dist/MG3-logs/20261119-sd-latest/ANALYSIS.md`](./dist/MG3-logs/20261119-sd-latest/ANALYSIS.md)):

- **What `v0.5.5` Proved Across 6 Fresh MG3 Boots (`P0 -> P1 -> P2 -> P0 -> P1 -> P2`, Exact Binary SHA-256 `3522b197...` Verified):**
  1. **iAP2, MFi 2.0C, AirPlay 210.81 & Live OPPO AA H.264/Audio Executed Cleanly — Eliminating Protocol Causes:**
     - `AS22` (`0x1D01`: `TR6226/58`, `ZP11_TT_MP5_02_31.01_171212_R`, `0x0007=[0xAE01]` only, `VehicleInfo: MG`) requests Control Session `v2` itself (`sessions=[(1,0,2)]`), Link-ACKed `0xAA05`, `0xAE01`, and `0x4E0C..0x4E0B` (`ack=0x0a` on `P0`/`P2`, `ack=0x06` on `P1`), returned `200 OK` across all 8 RTSP `:5000` calls (`/auth-setup`, `/setup`, `/info`, `RECORD`, `modesChanged`, `SETUP 110/100`), streamed `30` GOP-clean H.264 frames + `200` `S16BE` RTP audio packets + `3` `FEEDBACK 200 OK` (`P0`/`P2`), and TCP-ACKed `9003 B` video bursts `51.6 ms` before cutoff (`a055be54` `USBMON` L9813 -> L9830). `P1` properly held `MainScreen = 2/2` deferred with zero video/audio.
     - **Resolved Stage 1 Anomalies:** (a) Zero `ep0 Enable` on MG3 is intentional (`device_profile.rs` `0xc3` `CONFIG0_SETUP` routes `0xc0/0x53` + `0x40/0x51/1` in Config 0 without `SET_CONFIGURATION`, unlike desk host `25860af0`); (b) un-ACKed `67 B` untracked `0x4E0E` in `P2` is ignored by wired-only 2017 `AS22` (`0x0007=[0xAE01]`, non-causal since `P0`/`P1` omit `0x4E0E` and die identically); (c) `0789:0104` `"config 1 has 3 interfaces, different from the descriptor's value: 4"` matches exact `wTotalLength = 117 B` (`9 + 8 + 23 + 45 + 32 = 117 B`, `0 B` left for IF3; Linux overrides `bNumInterfaces -> 3` cleanly).
  2. **Exact Microsecond Clock Anchor (`0424:4501 Port1 Reset2 S -> first -71 = 5.027196..5.028464 s`):**
     - Across all 6 `v0.5.5` boots (`1.268 ms` spread; `5.026731..5.028464 s` = `1.733 ms` spread across all 16 `v0.5.3`–`v0.5.5` `usbmon` boots, vs `9.619 ms` on `Reset1`, `9.163 ms` on `SET_ADDRESS 3`, `17.4 ms` on `SET_CFG 1`, and `105.5 ms` on `SET_INTERFACE`), bulk URBs on `1:003` succeed up to **`5.007–5.008 s` after `PortStatus2` (`03051000`)** (`5.008351 s` in `v0.5.4` `51a0673e`, `5.007487 s` in `v0.5.5` `f88b4086`), then drop cleanly into `-71 EPROTO` (`4.251 ms` bracket in `a055be54`) while `0424:4501` (`1:002`) stays alive (`0` `-71`s, `0` `Ii:1:002:1` completions for `660..1060 ms`) until VBUS cuts.
     - **Definitively Eliminated:** iAP2/MFi/Control v2/`0x4E0E`, Network/DHCPv4 (IPv6-only `0b1fd5f9`/`a055be54` identical to DHCP boots), mDNS/`:7100`, AirPlay `MainScreen`/MFi-SAP (`v0.3.4` stalled at `AuthChallengeSent` & `v0.5.4 P1` `rtsp=0` identical), OPPO AA vs idle, H616 PHY0/MUSB `VBUS_ERROR`, and `SUSPEND_TIMEOUT`/LPM (`0` `PORT_SUSPEND`/LPM URBs, `autosuspend=-1`).
  3. **Honest Unresolved Root-Cause Boundary (`(A)/(B)/(C)/(D)`):** Existing logs isolate the cutoff to `0424:4501` (`AN2374` `ENUM_TIMEOUT = 5 s`) / Linux enumeration + `cdc_ncm` control handshake, leaving four hypotheses to separate via in-car A/B testing: **(A)** double `Reset2` vs single-reset `old_scheme_first=Y`; **(B)** omitted `USB_CDC_SET_NTB_INPUT_SIZE` (`21 86`, skipped when `dwNtbInMaxSize==16384` vs iPhone `12288/15224`); **(C)** early `cdc_ncm` `SET_INTERFACE(2,1)` overlap before iAP2 readiness (`CONFIG_USB_NET_CDC_NCM=m` allows userspace `modprobe` hold inside OTA); **(D)** `0424:4501:ak` quirk / AS22-side analyzer difference.
- **What `v0.5.6` Implements (`AUTO_STEP_SCHEMA = 56`, `AUTO_PROFILE_COUNT = 4`):**
  1. **Controlled 4-Profile Auto-Step Matrix (`runtime_config.rs`):** Adds `usb_old_scheme_first`, `ncm_ntb_iphone`, `ncm_defer_until_auth`, `hub_quirks_minimal` (`Default`: all 4 `true`, `auth_setup=false`, `post_power_4e0e=false`) cycling `P0-carlinkitFull-singleReset-ntbIphone-ncmDefer` -> `P1-singleReset-ntbIphone-fastNcm` -> `P2-ncmDeferPostAuth-ntbIphone-stdReset` -> `P3-ntbIphoneOnly-control`.
  2. **Host-Enumeration, NTB Size & RAII Post-Auth `cdc_ncm` Deferral (`bringup.rs`, `netif.rs`):** Writes `Y`/`N` to `/sys/module/usbcore/parameters/old_scheme_first`, drops/keeps `0424:4501:ak` via `compute_usbcore_quirks` (always preserving `0789:0104:ak,8086:9999:ak`), writes `12288`/`15224` to `/sys/class/net/{iface}/cdc_ncm/{rx_max,tx_max}` while `DOWN` (`configure_ncm_ntb_sizes`), prepends `ip -4 rule del` before `ip -4 rule add` while strictly preserving `wlan0` / `table 100` isolation, and uses crash-safe RAII `NcmHoldGuard` (`/run/modprobe.d/cp2aa-hold-ncm.conf` + `modprobe -r cdc_ncm` before `SwitchToHost`, releasing + `modprobe cdc_ncm` + `discover_carplay_iface(1200 ms)` right after `Iap2Handshake` `Ready` & `cp2aa-iap2` pump launch, always cleaned up in `Drop`).
  3. **Buffered `usbmon` & Snapshot Extensions (`usb_diag.rs`), iAP2 Limit Clamp (`iap2/session.rs`) & Web UI (`web.rs`, `index.html`):** Uses `UsbmonSink` (`BufWriter` 8 KiB / `20 ms` flush + immediate `flush + sync_data` on `-71`/`-32`/`-108`/`E`) so enum bursts never drop, logs `usbcore` parameters & `cdc_ncm` sysfs/module state, clamps `SYN+ACK` `max_outstanding`/`max_packet_len` to peer limits (`5`/`4086` for `AS22`) + fixes `on_packet` pure-ACK slice check, and adds `GET /api/carplay/autostep` + 4 live Web UI toggles.

---

## Previous continuation: Candidate v0.5.5 — Sub-`1.5 s` Fast Handshake, `AS22` `takeConstraint=1000` Screen Arbitration, GOP Continuity & Stable MAC (2026-11-19)

- **Built & Verified (`122/122` unit tests, `0` clippy warnings):**
  - `dist/cp2aa-daemon` (`dist/cp2aa-daemon-v0.5.5`, `aarch64-unknown-linux-gnu.2.36`, `3.7 MiB` stripped)
  - SHA-256: `3522b197d4f38f294123a1bd4ebee550712f45581e4cbf2173ed1947f7f5b73b`

v0.5.4 MG3 + OPPO Find N6 hardware test results (preserved 100% read-only in `dist/MG3-logs/20261119-sd-v054/`, complete forensic analysis in [`dist/MG3-logs/20261119-sd-v054/ANALYSIS.md`](./dist/MG3-logs/20261119-sd-v054/ANALYSIS.md)):

- **What `v0.5.4` Proved on Real Hardware:**
  1. **Isolated CDC-NCM DHCPv4 Server (`172.20.10.1/24` -> `172.20.10.2/24`) Worked on the First Try (`19 ms`):** `AS22` accepted `DHCPOFFER` + `DHCPACK` (`172.20.10.2`), sent Gratuitous ARP, upgraded `_airplay._tcp` mDNS with `A 172.20.10.2`, and carried full RTSP + H.264 + RTP audio + `FEEDBACK 200 OK` over IPv4 TCP/UDP (`172.20.10.1 <-> 172.20.10.2:5000`).
  2. **`AS22` (`AirPlay/210.81`) Never Uses `_carplay-ctrl._tcp` / `:7100`:** Across 6 boots (including `P1` waiting `4800 ms` with `dial_direct=false`), `AF_PACKET` + `:5353` captured **0** `_carplay-ctrl` queries and **0** `:7100` connects (`features = 0x444C0B80,0x1` has bit 37 = 0). `AS22` relies exclusively on direct `:5000` AirPlay RTSP dial.
  3. **Exact Hardware Mechanism & Five Compounding Bugs Found in `v0.5.4`:**
     - Microchip `0424:4501` (`AN2374` Dual-Role SmartHub) keeps High-Speed upstream alive while `AS22` runs an exact `5.000 s` `UDC2` (`0789:0104`) session-validation timer (`t_udc2_reset + 5.001..5.008 s` across 6 boots, followed `+808 ms` later by VBUS power cycle).
     - **Bug 1 (`2.45 s` Dead Wait):** `11` sequential `sysctl` subprocesses (`553 ms`) + `wait_invite_ms = 1800 ms` + `100 ms` `requestUI` wait delayed `IDR #1` + `FEEDBACK #1` to `t_reset + 4.53..4.78 s` right against the `5.000 s` cutoff.
     - **Bug 2 (`AS22` `takeConstraint = 1000` `MainScreen` Arbitration):** `AS22` `GET /info` specifies `MainScreen (resourceID=1): transferType=1 (Take), takeConstraint=1000 (Never), borrowConstraint=1000 (Never)`. `v0.5.4` only checked `takeConstraint == 100` (skipping `2/2 -> 1/1` screen sync on `P0`/`P2` while `P1` never dialed `:5000`), and ignored `requestUI` when `car_changed_modes == false`.
     - **Bug 3 (`VideoRing(8)` Burst of 8 Corrupted P-Frames After IDR #1):** `CP2AA-USBMON.log:3753–3762` caught `8` orphaned P-frames (`16.7 KB` with broken `frame_num` references from `VideoRing::new(8)` ring overflow) blasted to `AS22`'s hardware H.264 decoder within `4 ms` of `IDR #1`.
     - **Bug 4 (Random `cdc_ncm` MAC Every Boot) & Bug 5 (bplist `0x14` 16-Byte Ints / `40B` KeepAlive / Untested Post-Power `0x4E0E`):** Kernel `cdc_ncm` randomized `enx...` MAC on every boot (`FE:0B:7A:...`, `EE:38:26:...`, `9E:97:A8:...`), breaking USB-to-NCM session pairing.
- **What `v0.5.5` Fixes (`AUTO_STEP_SCHEMA = 55`):**
  1. **Sub-`1.5 s` End-to-End Handshake (`netif.rs`, `bringup.rs`, `runtime_config.rs`, `client.rs`):** Direct `/proc/sys/net/...` writes (`<1 ms` vs `553 ms`), `wait_invite_ms = 0` + `dial_direct = true` across all 3 profiles, zero redundant `ping`/`ip`/`resolvectl` spawns in the hot path, and inline `POST /feedback` #1 during `handshake()` — delivering valid `IDR #1` + `FEEDBACK #1` at `~1.5 s` (`3.5 s` margin before `5.000 s`).
  2. **Deterministic `cdc_ncm` MAC (`D0:81:7A:43:50:32`):** Enforced via `/run/systemd/network/01-cp2aa-carplay-ncm.link` + `ensure_stable_carplay_mac` before `AF_PACKET` bind so DHCP, mDNS, RTSP `/setup`, and `0x4E0E` share one permanent identity across reboots.
  3. **`MainScreen` Arbitration Compliance (`P0` Two-Step `2/2 -> 1/1` vs `P1` Strict `defer_screen_until_ui`):** `P0` performs Apple `2/2 -> 1/1` initial screen sync whenever `transferType == 1`; `P1` starts in `MainScreen = 2/2` (`1 Hz /feedback` keepalive, zero uninvited screen `SETUP`) when `takeConstraint >= 1000` and dynamically opens `1/1` + `SETUP / (110 & 100)` the instant `requestUI` or `changeModes(Untake)` arrives; `P2` adds untracked post-`0xAE01` `0x4E0E` (`24-hex` UDID + `D0:81:7A:43:50:32`).
  4. **Strict GOP Continuity (`VideoRing::new(64)` + `needs_idr_sync` + `take_idr_and_resync`) & Canonical bplist Encoding:** Guarantees zero orphaned P-frames ever reach `AS22`'s H.264 decoder, encodes `< 2^63` plist integers as standard `1..8B` `0x10..0x13` ints, and uses canonical `42B` `KEEPALIVE_STATS_BODY`.

---

## Previous continuation: Candidate v0.5.4 — Isolated CDC-NCM DHCPv4 Server (`172.20.10.1/24`), Clean iAP2 `0xAE01` Priority & Pre-iAP2 `:7100` Control (2026-11-19)

- **Built & Verified (`120/120` unit tests, `0` clippy warnings):**
  - `dist/cp2aa-daemon` (`dist/cp2aa-daemon-v0.5.4`, `aarch64-unknown-linux-gnu.2.36`, `3.7 MiB` stripped)
  - SHA-256: `7591c69ee23619a5a148f489a543527aabfceff6efbe954c575dd8d5dc295926`

v0.5.3 MG3 + OPPO Find N6 hardware test results (preserved 100% read-only in `dist/MG3-logs/20261119-sd-v053/`, complete forensic analysis in [`dist/MG3-logs/20261119-sd-v053/ANALYSIS.md`](./dist/MG3-logs/20261119-sd-v053/ANALYSIS.md)):

- **Two Wire-Level Root Causes Proven by `CP2AA-USBMON.log` & `CP2AA-CARPLAY.log`:**
  1. **Smoking Gun for `invites=0` Across All 57 Boots — `AS22` Runs a DHCPv4 Client (`udhcpc`) on `usb0`:**
     - `CP2AA-USBMON.log` captured `AS22` (`Bi:1:003:3`) transmitting a **`342-byte` Ethernet frame** (`NTB = 398B`, NDP datagram length `0x0156 = 342` = `14B Eth + 20B IPv4 + 8B UDP + 300B RFC 2131 BOOTP` = BusyBox `udhcpc` **`DHCPDISCOVER`**) within **`240 µs`** of `USB_CDC_NOTIFY_NETWORK_CONNECTION(1)`, retrying at `+0.95 s` and `+4.00 s`.
     - Because `v0.5.0`–`v0.5.3` slept `120 ms` before opening `AF_PACKET` and only parsed `sp=67, dp=68` (`DHCPOFFER`), `AS22`'s `0.0.0.0:68 -> 255.255.255.255:67` `DHCPDISCOVER` went unanswered — leaving `AS22` with zero IPv4 address on `usb0` (`_airplay._tcp` mDNS had `AAAA fe80::...` ONLY and zero `A` record), so `AS22` never queried `_carplay-ctrl._tcp` and never dialed `:7100/ctrl-int/1/connect` (`invites=0`), causing its `5,000 ms` `g_carplay` watchdog (`5.203508..5.203751 s`, `255 µs` spread!) to tear down `0789:0104`.
  2. **`v0.5.3` Regression — Unacked `0x4E0E` Blocked `0xAE01` (`PowerUpdate`):**
     - `AS22` (`2017` FW `171212`) immediately link-ACKed `{0x4E0C, 0x4E09, 0x4E0A, 0x4E0B}` (`< 50 ms` each) AND returned `200 OK (1076B)` to `POST /auth-setup` (`MFi-SAP` Curve25519), **but silently dropped `0x4E0E` (`DeviceTransportIdentifierNotification`)**, trapping `0xAE01` (`PowerUpdate`) behind `0x4E0E` in stop-and-wait `tx_queue`.
- **What `v0.5.4` Implements:**
  1. **Dual-Role Isolated CDC-NCM DHCPv4 Server (`172.20.10.1/24` -> `172.20.10.2/24`, `table 100`) + Pre-Up `AF_PACKET` Bind (`dhcp.rs` & `bringup.rs`):** Synchronously binds `AF_PACKET` (`SO_RCVBUF = 256 KiB`) **before** `ip link set enx... up`, immediately answers `AS22`'s `DHCPDISCOVER -> DHCPOFFER (172.20.10.2/24)` and `DHCPREQUEST -> DHCPACK (172.20.10.2/24)` (with valid IPv4 & UDP checksums, Option `54` Server ID, Option `51` Lease, Option `1` Mask, Option `3` Router, Option `6` DNS), logs the first 12 incoming L2 frames on `enx...`, and keeps `table 100` 100% isolated from `wlan0` (`192.168.50.1/24`).
  2. **Clean iAP2 Post-Auth Sequence (`iap2/session.rs`):** Removes `0x4E0E` completely on wired USB and gives `0xAE01` (`PowerUpdate`) front-of-queue priority (`send_priority_supported`) alongside `{0x4E0C, 0x4E09, 0x4E0A, 0x4E0B}`.
  3. **Pre-iAP2 `CarPlayDiscovery` (`:7100` `SO_BINDTODEVICE` + `40 ms` IPv4 mDNS Upgrade) & Sequential `:5000` Connect (`mdns.rs`, `client.rs`, `runtime_config.rs`):** Starts `:7100` + `:5353` `_carplay-ctrl._tcp` in `pre-iap2`, logs all incoming mDNS queries (`QR=0`), removes the premature `350 ms` `v4_seen_at` break in `wait_invite_ms`, dials candidates sequentially (`invite_peer` -> `airplay_v4` / `leased_acked_v4` -> `airplay_v6`), binds IPv4 UDP sockets to `172.20.10.1:0`, and bumps `AutoStepState` to `schema=54` (`P0`: DHCP Server + MFi-SAP + `1800 ms` invite wait; `P1`: pure `4800 ms` invite-only `dial_direct=false`; `P2`: gated `0xAE01`-only + plain RTSP).

---

## Previous continuation: Candidate v0.5.3 — Ungated `0x4E0E` Transport Binding, 3-Profile Auto-Stepper & Real-Time `usbmon` (2026-11-19)

- **Built & Verified (`119/119` unit tests, `0` clippy warnings):**
  - `dist/cp2aa-daemon` (`dist/cp2aa-daemon-v0.5.3`, `aarch64-unknown-linux-gnu.2.36`, `3.7 MiB` stripped)
  - SHA-256: `1886b5e8bc3f59f3367a8659e743bd2beb5835cdce17b50aa8b21c32f56fa2fd`
- **What `v0.5.3` Implements:**
  1. **iAP2 `0x4E0E` (`DeviceTransportIdentifierNotification`) + Post-Auth Identity Burst (`crates/carplay-target/src/iap2/session.rs`):** Sends `0x4E0E` carrying `param 0` = CDC-NCM/AirPlay MAC (`XX:XX:XX:XX:XX:XX\0`) and `param 1` = exact `05ac:12a8` USB `iSerialNumber` (`a3f89c124d7e08b56c2190ef43a781bc9204de61\0` or `000080200019211E21C1001E\0`) alongside `0x4E0C` (`DeviceUUIDUpdate`) and `0x4E09..0x4E0B` even when `AS22`'s `0x1D01` `param 7` lists only `[0xAE01]`, allowing Desay SV `CarPlaySDK` / CSM to correlate the post-role-switch iAP2 session with the pre-role-switch USB `05ac:12a8` device within its `5000 ms` role-switch guard.
  2. **Crash-Safe 3-Profile Auto-Stepper (`/data/carplay-auto.state`, `runtime_config.rs` & `bringup.rs`):** Automatically tests 3 protocol profiles in a single ~60 s MG3 plug-in (never advancing on desk/Wi-Fi restarts where `0789:0104` never enumerates) and permanently locks (`locked=1`) onto the first profile that holds a continuous session `>= 12 s`:
     - **Profile 0 (`P0-fullBurst-udid40`):** `AIS §12->§13`, full ungated `0x4E0C, 0x4E09, 0x4E0A, 0x4E0B, 0x4E0E` + `0xAE01`, 2017-era 40-hex UDID (`a3f89c12...`).
     - **Profile 1 (`P1-transportOnly-udid40`):** `AIS §12->§13`, ungated `0x4E0E` ONLY + `0xAE01` (keeps `0x4E09..0x4E0C` gated in case `AS22` rejects undeclared CSM updates), 40-hex UDID.
     - **Profile 2 (`P2-identFirst-udid24-mfiSap`):** `Ident->Auth`, full ungated `0x4E0C..0x4E0E`, split `0xAE01` ×2, 24-hex uppercase UDID (`000080200019211E21C1001E`), Curve25519 MFi-SAP `POST /auth-setup`, and initial `modesChanged(2/2 -> 1/1)` screen sync.
  3. **USB2 Autosuspend Lock + `changeModes` `TAKE (1)` Support:** Disables `usbcore.autosuspend` (`-1`) and forces `power/control="on"` on `usb1`, `1-1` (`0424:4501`), and `1-1.1` (`0789:0104`) so Microchip FlexConnect `HOST_DET` / `SUSPEND_TIMEOUT` never mistakes bus idle for an unplug; accepts `transferType=1` (`TAKE`) in `evaluate_change_modes` (`airplay/client.rs`).
  4. **Real-Time `usbmon` (`bus 1`) + `<3 ms` Synchronous Postmortem (`usb_diag.rs`):** Loads `usbmon` + `debugfs`, logs all Control, Hub Interrupt IN (`Ii:1:002:1`), iAP2 (`:1`), and error URBs (plus 48 preceding NCM URBs on trigger) with immediate `fdatasync` to `/data/logs/CP2AA-USBMON.log`, and writes sysfs + non-blocking `/dev/kmsg` tail synchronously (`<3 ms`) to `/data/logs/CP2AA-USB.log` before the `80 ms` VBUS power-cut window.

---

## Previous continuation: v0.5.2 Hardware Test Results & Complete Handoff Archive (2026-11-19)

v0.5.2 MG3 + OPPO Find N6 hardware test results (preserved 100% read-only in `dist/MG3-logs/20261119-sd-v052/`, detailed analysis in `dist/MG3-logs/20261119-sd-v052/ANALYSIS.md`):

- **What `v0.5.2` Proved Across 6 MG3 Boots (`#48..#53`):**
  1. `AS22` accepted Apple MFi AIS `§12 Auth -> §13 Ident` (`auth_first=true`) cleanly (holding `0xAE00`/`0xAE03` until after `0x1D02`), answered `TIMING 0xD2->0xD3`, streamed `30+` live AA video frames + `200` AA audio RTP packets, and returned `FEEDBACK #1..#3 -> 200 OK` with `{"streams": [{"sr": 48000.0, "type": 100}]}`.
  2. **iAP2 `Auth->Ident` vs `Ident->Auth` Refuted as Cutoff Cause:** All 6 boots still cut off at **`end - car_enum = 4.912–4.947 s`** (`end - req51 = 5.837–5.898 s`), identical to `v0.3.4` (`4.920 s`, failed `0xAA02`, zero AirPlay) and `v0.5.1` (`4.918 s`).
  3. **Top Untested Lead Identified (`handoff/03-NEXT-ROOT-CAUSE-LEADS.md`):** Because `AS22`'s `0x1D01` `param 7` lists only `[0xAE01]`, `send_supported()` suppressed all `0x4E09..0x4E0B` messages and we never implemented/sent **`0x4E0E` (`DeviceTransportIdentifierNotification` carrying `usbTransportIdentifier = <05ac:12a8 iSerialNumber>`)** — which Apple's `CarPlaySDK` uses (even without listing `0x4E0E` in `param 7`) to bind the post-role-switch iAP2 session to the pre-role-switch USB `05ac:12a8` iPhone within `5000 ms`! Second: isolating 5V power (data-only Y-cable) + `usbmon` on `bus 1` will keep the board alive across VBUS resets and separate `0424:4501` hub events from `0789:0104` gadget unbind at microsecond resolution.

---

## Previous continuation: v0.5.1 Forensic Root-Cause Proof & v0.5.2 Apple AIS §12→§13 Fix (2026-11-19)

v0.5.1 MG3 + OPPO Find N6 hardware test results (preserved 100% read-only in `dist/MG3-logs/20261119-sd-v051/`, detailed forensic report in `dist/MG3-logs/20261119-sd-v051/ANALYSIS.md`):

- **1-Click Web OTA, Desk Stability (`206.8 s+`), Live AA Video & Live AA Audio Proven Working:**
  - `boot_id=b3576320` ran `206.8 s+` on PC USB with `OPPO Find N6` attached and `wlan0` AP active — zero resets.
  - On MG3 (`boots ba1249a2, 2a6e9252, ffa8a842`), `SETUP /setup` (`200`), `GET /info` (`200`, `1024x600`, `carMic = speechRecognition @ 24000 Hz`), `RECORD /` (`200`), `modesChanged` (`200`), `SETUP (type=110)` (`200`), and `SETUP (type=100)` (`200`) all succeeded, streaming `30+` live H.264 frames (`ring.delivered=93`) + `200` `S16BE` RTP audio packets (`active=200`, `aa_media_in=79`) onto the MG3 head unit.
- **Exact 2-Step Cutoff Mechanism Proven (7 Hypotheses Definitively Refuted):**
  - Cross-correlating `CP2AA-CARPLAY.log` with `CP2AA-USB.log` (`boot_id=274f83d2`, lines `39229–39538`):
    1. `0789:0104` unbinds on `AS22` at **`t_config + 5.000 s`** (`uptime = 18.75 s`, `car_enum + 4.918 s`) -> `iap2 transport ended: Input/Output Error`.
    2. **`+400 ms` later (`uptime = 19.15 s`)**, `capture("boot +8s or later")` runs cleanly: **5V VBUS is STILL ON**, `extcon0` is STILL `USB=1 / USB-HOST=1`, and Microchip `0424:4501` (`usb 8-1`) is STILL enumerated on `ehci0` with zero kernel errors.
    3. Only `~450–500 ms` after `0789:0104` stops does `AS22` revert `0424:4501` to Host and pulse 5V VBUS OFF/ON, cutting power to the USB-powered Orange Pi Zero 2.
  - Refuted 100% by direct evidence: (1) 5V power brownout, (2) H616 PHY/MUSB role bug, (3) `0424:4501` hub hardware timeout, (4) USB2 LPM, (5) CDC-NCM DHCPv4/IPv4 (`0` frames from MG3), (6) `_carplay-ctrl` `:7100` invite (`0` queries), (7) missing `MainAudio` stream (`200` RTP pkts sent).
- **Root Protocol Defect Identified (`v0.3.4` == `v0.5.1` `4.918–4.920 s` Invariant):**
  - `v0.3.4` (failed `0xAA02` auth, **zero** AirPlay TCP packets) and `v0.5.1` (full AirPlay video+audio) hit the **exact same `4.918–4.920 s` (`t_config + 5.000 s`)** `AS22` USB/iAP2 role-switch watchdog.
  - Per Apple MFi Accessory Interface Specification (**§12 Accessory Authentication -> §13 Accessory Identification**), a real iPhone runs `0xAA00..0xAA05` **FIRST** upon `Synced`, and sends `0x1D00..0x1D02` **AFTER** `0xAA05`. `v0.3.4`–`v0.5.1` inverted this (`0x1D00 -> 0x1D02` sent unauthenticated *before* `0xAA00`), causing `AS22` to ignore `0x1D02` at `.247` and wait after `0xAA05` (`.505`) for authenticated identification that never arrived.
- **Candidate v0.5.2 (1-click Web OTA `dist/cp2aa-daemon`):**
  1. `iap2/session.rs`: Runs Apple MFi AIS `§12 Authentication (0xAA00..0xAA05)` -> `§13 Identification (0x1D00..0x1D02)` -> `0xAE01 PowerUpdate` by default (`auth_first=true`), with automatic `750 ms` fallback to `0x1D00` if any accessory ignores pre-ident `0xAA00`, plus `power_split` knob (`0xAE01` ×2 vs combined).
  2. `bringup.rs`: Signals `session_stop` and captures immediate `usb_diag` postmortem on `cp2aa-iap2` exit; logs full `runtime_config` summary in `CP2AA-CARPLAY.log`.
  3. `airplay/client.rs` & `index.html`: Logs untruncated `/info` (`modes`, `audioFormats`), `timingPort` `0xD2->0xD3`, and `/feedback` replies; exposes `Auth First (AIS §12→§13)` & `Split 0xAE01` checkboxes in Web UI (`http://192.168.50.1/`).

---

## Previous continuation: v0.4.1 First-Principles Root-Cause Proof & Complete v0.5.1 Release (2026-11-19)

v0.4.1 MG3 + OPPO Find N6 hardware test results (preserved read-only in `dist/MG3-logs/20261119-sd-v041/`, detailed report in `dist/MG3-logs/20261119-sd-v041/ANALYSIS.md`):

- **iAP2 Full-Duplex (`0xAA05` + `0xAE01`) + Live Video + Capacitive Touch Verified on Real Hardware:**
  - `0xAA05` and `0xAE01` (`1000 mA`, `charge=1`) delivered and ACKed (`seq=0x5f, ack=0x06`) by `t_attach + 0.90 s` with zero iAP2 timeouts.
  - Live `OPPO Find N6` Android Auto H.264 video (`81` frames) and live MG3 capacitive touch (`x/32767, y/32767`) worked end-to-end.
  - **Millisecond-Exact Proof of `5.020 s` `0789:0104`-Attach Watchdog:** Across `v0.3.4` (`Δ 5.021 s`) and all `v0.4.1` boots (`Δ 5.018 s`, `Δ 5.018 s`, and `Δ 5.022 s` with **no phone plugged into USB-A**), `AS22` (`0789:0104` NXP i.MX6 Linux CarPlay BSP) tore down `g_carplay` at `t_attach + 5000 ms` (`+20 ms` teardown) and cycled VBUS ~`400 ms` later.
- **Definitive Root Causes Resolved in `v0.5.0`:**
  1. **Built-in Isolated CDC-NCM DHCPv4 + RFC 3927 IPv4LL Client (`carplay_target::dhcp`) & `_carplay-ctrl._tcp` IPv4 `A` Record:** `v0.4.1` left `enx...` with `A=None` (`invites=0`, `requestUI` never sent). `v0.5.0` starts an `AF_PACKET` DHCPv4 + RFC 3927 `169.254.x.y/16` + Gratuitous ARP client in `pre-iap2` (**in parallel with iAP2**, pinned to isolated `table 100` with `wlan0` overlap protection and zero default routes) and publishes both `A` and `AAAA` immediately so `AS22`'s `CarPlayControlClient` can dial `:7100/ctrl-int/1/connect`.
  2. **CarPlay `MainAudio = 1/1` + Live Android Auto PCM -> `S16BE` RTP Audio (`carplay_target::audio` / `aa-sink`):** Claims `MainScreen = 1/1` and `MainAudio = 1/1` in `modesChanged`, negotiates `SETUP /` `type=100` (`48 kHz` / `44.1 kHz` stereo `S16BE` + RTCP socket), and streams Android Auto `CH_MEDIA_AUDIO` + upsampled `CH_GUIDANCE_AUDIO` / `CH_SYSTEM_AUDIO` (with navigation ducking and idle zero-PCM silence).
  3. **Screen Framing Order, Unified MAC Identity & Avahi Isolation:** Unconditionally primes `ring.last_idr()` before `maintain()`, blocks `opcode=2/5` on `dataPort` until `opcode=1` (`VideoConfig`) is sent, races `:5000` alongside `:7000` without blind delays, unifies `enx...` MAC across DHCP / `_carplay-ctrl` `id=` / `/setup` `deviceID`, and confines `avahi-daemon` to `wlan0,br-dev`.
  4. **Bidirectional Car Microphone (`speechRecognition` / `telephony` `input=true`) -> Android Auto `CH_MIC`:** Whenever the Android phone sends `MEDIA_MICROPHONE_REQUEST (open=true)` (Google Assistant / voice search / calls), `Client` dynamically tears down output-only `media`, announces `speechMode=2` / `phoneCall=1`, opens `SETUP / (type=100, input=true, dataPort=<our_mic_udp>)`, converts incoming CarPlay `S16BE` RTP packets (`8..48 kHz` -> `16 kHz mono S16LE`), and streams encrypted `MEDIA_DATA` onto `CH_MIC` (seamlessly returning to `48 kHz` stereo `media` when `open=false`).
  5. **Web UI Live CarPlay Knobs (`/data/carplay.conf`) & 1-Click Web OTA (`http://192.168.50.1/`):** Live toggles (`dhcp`, `audio`, `mic`, `wait_invite_ms`, `power_ma`, `dial_direct`) + `CP2AA-CARPLAY.log` viewer + zero-password OTA upload.

---

## Previous continuation: v0.4.0 OPPO Find N6 Live AA Stream Proven on MG3 + v0.4.1 Full-Duplex iAP2 Fix (2026-11-19)

v0.4.0 MG3 + OPPO Find N6 hardware test results (preserved read-only in `dist/MG3-logs/20261119-sd-v040/`, detailed report in `dist/MG3-logs/20261119-sd-v040/ANALYSIS.md`):

- **Android Auto Wired (`aa-sink` over USB-A) — 100% Working on Real Hardware!**
  - User's **`OPPO Find N6` (`22d9:2764` -> AOA2 `18d1:2d00` on `5200000.usb` bus 2)** switched to AOA2 automatically, negotiated GAL `1.7`, completed TLS 1.2 client-cert auth in **25–48 ms**, discovered `OPPO CPH2765`, and streamed **live H.264 Android Auto video** onto the 2019 MG3 (`1024×600`) screen!
  - MG3 `/info.hidDevices` parsed automatically: `Buttons` (`31B`), `Telephony` (`29B`), and `TouchScreen` (`uuid=bac649c0-0e19-4f40-a22d-f74b3a4f2422`, `report_id=false`, `max=32767x32767`).
  - **5V Power Sag & USB2 LPM Ruled Out 100%:** 2 boots without phone and 4 boots with OPPO Find N6 behaved identically down to the millisecond, and CDC-NCM (`enx...`) continued streaming H.264 TCP packets cleanly (`delivered=87`) while iAP2 Bulk OUT timed out.
- **Exact Root Cause of Remaining ~4.92s Flicker Loop Proven:**
  - Across `v0.3.4` (no auth: `4.920s, 4.920s, 4.919s`), `v0.3.5` (`4.910s, 4.907s, 4.919s`), and `v0.4.0` (`~4.92s`), MG3 (`0424:4501` Microchip FlexConnect Hub -> `0789:0104` Desay SV `AS22`) enforces an exact **5.000-second** iAP2 session-ready / `StartPowerUpdates (0xAE00)` watchdog from `SET_CONFIGURATION(1)`.
  - Synchronous single-threaded `HostBulk` (`rusb`) starved `ep_in = 0x81` whenever `write_bulk(0x01)` blocked at `AuthOk + 5 ms` (attempting a `9-byte` pure ACK while MG3 sent `0xAE00` + `ACK(0xAA05)` + `0xAE03` and launched `AirTunes`), and then **exited `pump()` and called `release_interface(0)`** at `+2.12 s` without ever transmitting `0xAE01` (`PowerUpdate`).
  - Also spotted in `CP2AA-DIAG.txt`: Armbian's `/run/systemd/network/10-netplan-all-eth-interfaces.network` sorted before `40-cpncm0.network` and matched `enx...` (`cdc_ncm`).
- **Candidate v0.4.1 (daemon OTA — Full-Duplex iAP2 + Non-Fatal NAK Recovery + Networkd Guard):**
  1. `iap2/transport.rs`: Wraps `rusb::DeviceHandle` in `Arc` and spawns a dedicated continuous `cp2aa-iap2-rx` (`ep_in = 0x81`) reader thread immediately on `open_first()`, drains queued `ep_in` packets before every `ep_out` write, coalesces redundant `9-byte` pure ACKs, and makes `200 ms` Bulk OUT NAKs non-fatal (`write_outcome -> Ok(false)`) so `pump()` never drops Interface 0 during `AirTunes` startup.
  2. `iap2/session.rs`: Emits `ControlRx` + bounded wire hex traces to `CP2AA-CARPLAY.log`, sends a single atomic `0xAE01` (`PowerUpdate`) with all subscribed parameters in ascending ID order (clamped in-place to `0xAE03` `AvailableCurrentForDevice`), and schedules fast `220 ms` NAK resends carrying the freshest `ack`.
  3. `netif.rs` & `bringup.rs`: Installs `/run/systemd/network/01-cp2aa-carplay-ncm.network` (`Driver=cdc_ncm` -> `Unmanaged=yes`) and reloads `systemd-networkd` at startup.
  - 104 tests + `fmt --check` + `clippy -D warnings` pass. **Ready for MG3 + OPPO Find N6 test.**

---

## Previous continuation: v0.3.5 rendered video on MG3 (`1024x600`) + v0.4.0 Stable CarPlay & Full Android Auto Bridge OTA (2026-11-19)

v0.3.5 MG3 hardware test results (preserved read-only in `dist/MG3-logs/20261118-sd-v035/`, detailed report in `dist/MG3-logs/20261118-sd-v035/ANALYSIS.md`):

- **Video Rendered on Physical 2019 MG3 Screen (`1024×600`) 3/3 Boots!**
  - MFi 2.0C 20-byte RSA challenge (`0xAA02`) -> `0xAA03` (`128B` signature in ~290 ms) -> `0xAA05` -> `State(Ready)`.
  - Discovered MG3 AirPlay receiver via `_airplay._tcp.local.` mDNS SRV on **`[fe80::8003:a6ff:fe60:4144%enx...]:5000` (port `5000`)**.
  - Plaintext RTSP (`et=1`): `SETUP /setup` (`eventPort=49154..49160`), `GET /info` (`1024x600`, `statsKeepAlive=true`, `statusFlags=4`), `RECORD /`, `POST /command` (`modesChanged`), `SETUP /` (`type=110`, `dataPort=49155..49161`), streamed 83 AES-128-CTR H.264 frames per boot onto the MG3 display.
- **Exact Root Cause of ~6.04s Reboot Loop Proven (`CP2AA-USB.log` lines 22058–22090):**
  - At `t_auth + 5 ms`, MG3 sent `0xAE00` (`StartPowerUpdates`) + `0xAE03` (`PowerSourceUpdate`).
  - `flush_power_updates()` sent two `0xAE01` packets (`22B` + `21B`) only `0.4 ms` apart (`io.read(15ms)` returned immediately because `0xAE03` was already buffered in `ep_in`) — well under MG3's `cumulative_ack_timeout_ms = 22 ms` and simultaneous with `Stage::IsolateNcm` (`ip link set up` -> `cdc_ncm` `SET_INTERFACE(2, 1)`).
  - Packet #2 (`len=21`) blocked `HostBulk::write` (`2500 ms` timeout), starving `ep_in` so `0xAE03` timed out after `4 × 1.0 s` retransmissions and MG3 cycled 5V VBUS at `6.04s`.
- **Candidate v0.4.0 (daemon OTA — Stable CarPlay + Complete Android Auto Phone Sink):**
  1. **iAP2 Stop-and-Wait & Pre-iAP2 NCM Isolation:** `Iap2Device` (`tx_queue`) keeps strictly `<= 1` unacknowledged DATA packet in flight at a time (waiting for link ACK before sending the next `0xAE01`), `flush_outputs` enforces `>= ack_spacing_ms()` (`26 ms`) between Bulk OUT writes (`500 ms` per-attempt timeout), and `BringUp::run` brings `enx...` UP (+ 150 ms settle) **before** starting iAP2 so `SET_INTERFACE(2, 1)` never overlaps post-auth iAP2 traffic.
  2. **Dynamic Stream Switch & MG3 Touch/NightMode Pass-Through (`airplay/client.rs`):** Parses `/info.hidDevices` USB HID report descriptors for exact digitizer `(max_x, max_y)`, forwards `Touch` + `NightMode` to `aa-sink`, detects `SPS/PPS` changes on IDR to emit a fresh `OP_VIDEO_CONFIG` (`enc_w × enc_h` from `parse_sps`), and maintains monotonic 90 kHz PTS across `test-pattern <-> Android Auto` transitions.
  3. **Full Clean-Room Android Auto Sink (`crates/aa-sink`):** USB-A AOA2 host prober (strictly excluding USB0 CarPlay `5100000/5101000/5101400.usb`!) + TCP `:5288` wireless listener + `:5277` outbound dialer, TLS 1.2 client (`rustls` + `ring`, loading `/data/aa/{headunit.crt,headunit.key}` with X.509 v1 client cert support), GAL v1.6 (`Version 1.6`, unencrypted `AuthComplete` & `PingResponse`, encrypted `ServiceDiscovery` with Video H.264 BP + PCM sinks + 16kHz Mic source + Capacitive Touch + DrivingStatus/NightMode sensors), zero-copy Annex-B -> AVCC converter (`AaVideoConverter`) feeding `VideoRing`, Web UI `/api/aa/{status,cert,connect}` + `scripts/cp2aa.ps1 fetch-aa-cert` / `setup-aa-cert`.
  - 103 tests + `fmt --check` + `clippy -D warnings` pass. **Pending MG3 + Android phone test.**

---

## Previous continuation: v0.3.4 MFi 2.0C certificate captured on MG3 + end-to-end spec-verified v0.3.5 OTA (2026-11-18)

v0.3.4 MG3 hardware test results (preserved read-only in `dist/MG3-logs/20261118-sd-v034/`):

- **Pre-iAP2 NCM Serialization + Certificate Retrieval SUCCEEDED 3/3 times!**
  - `pre-iap2 NCM bind check` (`enxc2bd64d09182` / `enx027bbc485dc3` / `enx5a60f4efcd1d`) resolved the `v0.3.3` `cdc_ncm` `SET_INTERFACE` stall completely.
  - Reached `SynReceived` -> `Synced` -> `IdentificationStarted` -> `Identified("AS22")` -> `IdentificationAccepted` -> `AuthCertRequested` -> **`Certificate(...)` (908-byte PKCS#7 DER chain received in ~2 ms!)**.
- **Exact Root Cause of `AuthChallengeSent` -> `Input/Output Error` (+4.920 s ± 1 ms) & Physical Reboot Loop:**
  - Decoded MG3's 908-byte PKCS#7 certificate: Issuer `Apple iPod Accessories Certification Authority`, Subject `CN=IPA_2222AA180523AA04AA6206AA627292`, **RSA-1024 (`1.2.840.113549.1.1.1`) + SHA-1 (`1.2.840.113549.1.1.5`)** -> **Apple Authentication Coprocessor 2.0C** (NOT 3.0 ECDSA!).
  - Coprocessor 2.0C's I2C `Challenge Data` register (`0x20`/`0x21`) requires a **20-byte** (`0x0014`, SHA-1 digest size) challenge; `v0.3.4` sent **32 bytes** (MFi 3.0 SHA-256 size), which the MG3's MFi 2.0C chip rejected.
  - At **exact `5.000 s`** (`4.920 s ± 1 ms` post-enumeration across all 3 boots), MG3's CarPlay accessory auth watchdog reset `USB4501` back to Host by toggling 5V VBUS off/on, cutting 5V power to the Orange Pi Zero 2 and causing the reboot loop.
- **Candidate v0.3.5 (daemon OTA — comprehensive end-to-end CarPlay spec audit):**
  1. `iap2/session.rs`: Dynamically selects **20-byte** challenge for MFi 2.0C RSA (`1.2.840.113549.1.1.1` / `IPA_`) vs **32-byte** for MFi 3.0 ECDSA (`1.2.840.10045.2.1`), and handles `0xAE00`/`0xAE03`/`0xAE02` Power subscriptions (including early `0xAE00` during auth).
  2. `airplay/mdns.rs`: Starts dual-stack `:7100` HTTP `/ctrl-int/1/connect` server (answering `HTTP/1.1 200 OK\r\n\r\n` + close instead of the broken `RTSP/1.0 200 OK`) and `SO_BINDTODEVICE` 399-byte iPhone `_carplay-ctrl._tcp.local.` mDNS announcer (with NSEC + `ip6.arpa.` PTR) + `_airplay._tcp.local.` browser **immediately** upon NCM bring-up.
  3. `airplay/client.rs` & `video.rs` & `h264.rs`: Races all discovered IPv6/IPv4 AirPlay candidates, sends full `modesChanged` `appStates` (`phoneCall`, `turnByTurn`, `speech`/`speechMode=-1`) + Apple Spec §23.3.4.1 Initial Screen Sync (`2/2 -> 1/1`), answers `changeModes` (`Untake`/`Borrow`/`Unborrow`) with `{status: 0, params}`, honours `forceKeyFrame`, sets `OP_VIDEO_CONFIG` `params[0]=0`, strips `AUD` NALUs, and wraps `cp2aa-daemon/src/carplay.rs` in an automatic peripheral-rollback reconnect loop.
  - 101 tests + clippy `-D warnings` pass. ARM64 binary: `dist/cp2aa-daemon` (`dist/cp2aa-daemon-v0.3.5`). **Pending MG3 test.**

---

## Previous continuation: Major MG3 breakthrough on v0.3.3 + candidate v0.3.4 OTA (2026-11-18)

v0.3.3 MG3 hardware test results (preserved read-only in `dist/MG3-logs/20261118-sd-v033/`):

- **H616 USB0 Host Switch + MG3 Enumeration SUCCEEDED 5/5 times!**
  - `phy-5100400.phy.0: Changing dr_mode to 1`, `USB-HOST=1` in ~269 ms.
  - MG3 enumerated on `ehci-platform` (`5101000.usb`): `1-1` (`0424:4501` hub) -> `1-1.1` (`0789:0104`, `"CarPlay Accessory"`).
  - Stock Linux `cdc_ncm` bound cleanly with a valid MAC (`52:4c:13:88:ea:5d`, no out-of-tree `cdc_ncm` patch needed!) and udev renamed `usb0` -> `enx524c1388ea5d`.
- **iAP2 Link Sync + Identification SUCCEEDED on Real MG3 Hardware 5/5 times!**
  - Reached `SynReceived` -> `Synced` -> `IdentificationStarted` -> `Identified` -> `IdentificationAccepted`!
  - MG3 identity (`0x1D01`): `Huizhou Desay SV Automotive Co.,Ltd.`, `AS22` (`TR6226/58`), FW `ZP11_TT_MP5_02_31.01_171212_R`, `VehicleInfo: MG`.
- **Exact cause of stop at `IdentificationAccepted` (`Operation timed out` at `1003.8 ms`):**
  - As expected for racing iAP2 Bulk OUT during NCM probe: `HostBulk::open_first()` claimed Interface 0 at `13.38s` while `cdc_ncm` was probing Interface 1/2 (`13.41s–13.49s`), and `0xAA00 RequestAuthenticationCertificate` was sent back-to-back right after `0x1D02 IdentificationAccepted` with a `1000 ms` `write_bulk` timeout. The car serialized NCM `SET_INTERFACE` against Bulk OUT for >1.0s, triggering `Operation timed out`; ~5.5s later (`uptime > 18.67s`) MG3 cycled VBUS because auth had aborted.
  - Also caught downstream bugs from the real log before hitting them: `enx524c1388ea5d` vs hardcoded `"cpncm0"`, `ip -6 route flush` removing `fe80::/64` in `main`, and missing `0789:0104:ak,0424:4501:k` usbcore LPM quirks.
- **Candidate v0.3.4 (daemon OTA only — no reflash needed):**
  - Waits up to 1.5 s after claiming iAP2 for `cdc_ncm` bind + `udevadm settle` (`enx524c1388ea5d`) before pumping iAP2.
  - Drains `ep_in` (`15 ms`) between consecutive `Output::Send` frames + `2500 ms` `write_bulk` timeout with 3 retries & `clear_halt`.
  - Dynamically discovers/isolates `enx524c1388ea5d` (preserving `fe80::/64`), verifies non-tentative `fe80::`, sets `0789:0104:ak,0424:4501:k` usbcore quirks + `power/control=on`, and makes `_carplay-ctrl` mDNS best-effort.
  - 95 tests + clippy `-D warnings` pass. ARM64 binary: `dist/cp2aa-daemon` (`dist/cp2aa-daemon-v0.3.4`), SHA256 `b6e8d49637458afffc0d8da4995966b1e22aed4c8c373debfcacd7e40fab8158`. **Pending MG3 test.**

---

## Previous continuation: MG3 v0.3.2 log analysis + sunxi PHY reroute fix v0.3.3 OTA (2026-11-18)

v0.3.2 hardware results (preserved read-only in `dist/MG3-logs/20261118-sd-v032/`, zero SD writes):

- **Read-only `/boot` & Wi-Fi fixes verified on hardware:** `E:/armbianEnv.txt` remained 100% intact (279 bytes) across 6 MG3 power cycles; `hostapd@wlan0` ran cleanly as `Type=simple` with zero 90s systemd timeouts; `/` has 466 MiB free (75%), `/data` 51 MiB free (1%).
- **Exact root cause of MG3 reboot loop proven from `CP2AA-CARPLAY.log` + `CP2AA-USB.log` + Linux 6.12 `sunxi.c`:**
  - Across all 6 MG3 boots (`5610e2e4`, `0e88ce11`, `0c07f28d`, `856d981b`, `bcfebea1`, `173bcfab`), MG3 enumerated `05ac:12a8` and sent `0xc0/0x53` + `0x40/0x51 wValue=1` role switch ~1.3s after UDC bind.
  - `SwitchToHost` previously called `g.unbind()` **before** `role::switch_to(Role::Host)`. In `drivers/usb/musb/sunxi.c`, `g.unbind()` -> `musb_stop()` -> `sunxi_musb_disable()` clears `SUNXI_MUSB_FL_ENABLED` (`sunxi.c:316`). Subsequent write of `"host"` to `musb-hdrc.4.auto/mode` scheduled `sunxi_musb_work()`, which saw `SUNXI_MUSB_FL_ENABLED == 0` (`sunxi.c:102`) and returned immediately without calling `phy_set_mode(PHY_MODE_USB_HOST)` or `sun4i_usb_phy0_reroute(0)`.
  - Confirmed in `CP2AA-USB.log`: after `host command returned`, `/sys/class/extcon/extcon0/state` remained `USB=1 / USB-HOST=0` and `dmesg` lacked `phy-5100400.phy.0: Changing dr_mode to 1`. Seeing a dead USB bus after switching itself to Device mode, the MG3 head unit timed out (~3s) and power-cycled VBUS.
- **Candidate v0.3.3 (daemon OTA only — no reflash needed since SD v0.3.2 is clean):**
  - `bringup.rs` now calls `role::switch_to(Role::Host)` **while the gadget is still bound** (`SUNXI_MUSB_FL_ENABLED == 1`), triggering the full `phy-sun4i-usb` reroute (`EXTCON_USB_HOST=1`, `OTGCTL_ROUTE_MUSB=0` -> `ehci0`/`ohci0`), and only then unbinds/removes MUSB.
  - `role.rs` requires `/sys/class/extcon/extcon0/state` `USB-HOST=1` (1500 ms budget + 20 ms settle) when present, rejecting `(null)` while `USB-HOST=0`.
  - `iap2/transport.rs` matches `5101400.usb` (`ohci0`) alongside `5101000.usb` (`ehci0`).
  - 95 tests + clippy `-D warnings` pass. ARM64 binary: `dist/cp2aa-daemon` (`dist/cp2aa-daemon-v0.3.3`), SHA256 `1a7b6ce79e62df089c06b05d51c32419cf4c4e9af33fbd94b92a07aa82519b4e`. **Pending hardware test.**

---

## Previous continuation: Wi-Fi/SD corruption, candidate v0.3.2 (2026-11-18)

User reports fewer/no power cycles with v0.3.1 OTA, but Wi-Fi absent. SD is still E:.
Initial request: prefer OTA, no new ROM if avoidable; user then explicitly allowed ROM if needed.
Evidence saved to `dist/MG3-logs/20261118-sd-v031-wifi/`. **No writes/repair to E: yet.**

Confirmed findings:

- Boot manifest is still v0.3.0, while log shows v0.3.1 (OTA on same image).
- E:/armbianEnv.txt is now 280 bytes of kernel log fragment starting `509 certificates for regulatory
  database`, NOT valid boot config. Known-good prior contents with root UUID
  bbf751d2-3f25-4d9e-8323-f27c69425203 are in dist/MG3-logs/20261118-sd-v030/armbianEnv.txt.
  Cause of corruption is unproven. Cannot infer SD/reader defect vs power-loss/FAT issue from content alone.
- chkdsk E: read-only attempt could not launch (Windows Access denied). No /f or other repairs attempted.
- CP2AA-DIAG.txt is from an older stable boot (~2 minutes uptime); wlan0 AP existed and OPPO phone
  connected/received DHCP. hostapd kept restarting: `start operation timed out` at ~90 seconds.
- Inspected actual Debian <hostapd@.service> in v0.3.0 image: Type=forking, PIDFile=/run/hostapd.%i.pid,
  default ExecStart uses -B. Our override replaced ExecStart with FOREGROUND hostapd but failed to set
  Type=simple/PIDFile=. This is a definite OS service configuration bug.
- Rsyslog /var/log/syslog logs repeatedly hit ENOSPC. Fresh v0.3.0 image root filesystem is 97% used,
  only ~45 MB free. Actual boot overlay/full filesystem not yet identified: diagnostics lacked df/mounts.
- Latest v0.3.1 boot ID 414127d5-a6cd-427b-8d9d-755f1ee5c416 has snapshots at uptime ~13 seconds,
  enters Iap2Handshake in journal after host command; persistent CarPlay log stops at SwitchToHost.
  No later snapshots/iAP2 success in this capture. UWE5622 initialized successfully. VBUS_ERROR occurs
  while b_idle; not proof of physical power failure. Older stable boot ID cfe3... was an OTA at uptime99.

Implemented plan for this continuation (historical task list):

1. Fix hostapd override Type=simple, clear PIDFile, correct file modes.
2. Disable rsyslog and ForwardToSyslog; retain bounded volatile journald, /data persistent diagnostics.
3. Stop automatic log writes/remount RW to FAT /boot (daemon, usb_diag, selftest, daemon service).
   Persist logs to journaled ext4 /data only; explicit export to FAT on request, then remount read-only.
   Preserve ability to download all logs via Web UI; consider Export SD button.
4. Add df/mount/memory diagnostics, maintain read-only boot/root policy; consider 2 GiB image for headroom.
5. Build v0.3.2 full ROM because boot filesystem/config + OS services need repairs; user allowed this.
   Do not claim current E: card fixed or new MG3 handshake success. Fresh flash creates a clean boot FS.

Implementation now applied in source, workspace version **0.3.2**:

- hostapd Type=simple/PIDFile= and config mode0644; rsyslog removed/disabled/masked,
  journald ForwardToSyslog=no. Image size increased to 2048 MiB (old root image only45MB free).
- carplay and USB snapshots write only /data/logs; bounded 4MB active+previous file per log.
  Rotation unit test added; 94 tests pass. Boot selftest writes /data/logs and includes df/mounts/memory.
- daemon service remounts /boot read-only. No automatic FAT log writers remain in our source.
- Explicit log export uses a lock, remounts boot RW only during export, then syncs/remounts RO via trap.
  New Web UI Export logs to SD boot button and POST /api/logs/export-sd.
- USB mode writes explicitly remount boot RW then RO, including on write errors.
- verify-rom.sh requires correct hostapd Type/PIDFile/mode, masked rsyslog, no syslog forwarding,
  data-only selftest, readonly boot startup and >200MB root free on v0.3.2+.

Final v0.3.2 cross-build and full ROM build/verification completed. Artifacts:

- `dist/OPi-CP2AA-v0.3.2-MG3-test-Zero2-20261118.img` — 2,147,483,648 bytes (2 GiB)
- Same basename `.img.xz` — compressed image
- `dist/OPi-CP2AA-v0.3.2-SHA256SUMS.txt` — image hashes
- `dist/rom-v0.3.2-build.log`, `dist/rom-v0.3.2-verification.log` (archived historical artifacts)

Read-only fsck.fat and e2fsck -fn passed, root UUID verified against boot config:
177dc648-6146-448b-891b-b377253e426e. Root is ~70% occupied with 541 MiB free. Correct
hostapd Type/PIDFile/permissions, masked rsyslog, no syslog forwarding, data-only selftest,
readonly boot startup, UWE5622/UAC1 modules and helper files verified inside the actual image.
QEMU executed `cp2aa-daemon 0.3.2` from that image. Daemon SHA256:
b3be561bda0fa39565331829fdcd841b2e44a0f323a9358f6e0eb70fa9864fb3.

E: card is unchanged; fresh flash is the selected recovery path, not a claim that the corrupt
FAT has been repaired. Cause of FAT corruption and latest-board freeze remains unknown.
**v0.3.2 has not been boot-tested or accepted by MG3 yet.** User asked to finish this candidate,
save all context/source/evidence, then Gemini will continue. The next action is stable desk-power
boot/Wi-Fi verification for >2 minutes, then the MG3 test and new /data diagnostics.

---

## Latest hardware continuation: v0.3.1, 2026-11-18

The owner tested v0.3.0 with MG3: still power cycling. SD boot partition is drive E: on Windows,
label armbi_boot, USB disk 1 (30,989,615,104 bytes). No SD writes or filesystem repair performed.
Evidence copied to `dist/MG3-logs/20261118-sd-v030/` (CarPlay log, release manifest, armbianEnv).

**New facts from the actual MG3 log:**

- v0.3.0 multi-configuration gadget binds on musb-hdrc.4.auto.
- At least two sessions receive C0/53 capability query then 40/51 wValue=1 role switch.
  MG3 is reaching the CarPlay role-switch path; this is no longer a hypothetical reference-car result.
- One session has EINVAL while ACKing 40/51. Another ends after `stage SwitchToHost`.
- Last session errors at SwitchToHost because mode readback is `(null)`, ~614 ms after entering stage.
- No iAP2, NCM or AirPlay success recorded. No CP2AA-DIAG.txt exists on the boot partition.
- Repeated wall-clock timestamps reset, but old logs lack boot IDs; cannot definitively distinguish
  daemon restarts, host port resets, kernel panic or supply collapse from this evidence alone.

**v0.3.1 changes in source:**

- For the MUSB Mode knob only, `(null)`/undefined after a successful host write defers verification
  to actual USB0 enumeration. It is NOT classified as confirmed host state. Contradictory readable
  states and generic usb_role errors still fail. This fixes an overly strict v0.3.0 check.
- ACK SETUP before persistent logging; explicit libc read for zero-length FunctionFS OUT ACK.
  EINVAL/EIDRM (a canceled/no-longer-pending request) is logged and skipped without switching roles.
- Bounded deferred logger still fsyncs every line on its own thread. ep0/role-switch/iAP2 paths no
  longer wait for FAT/ext4 fsync, which took hundreds of ms in some v0.3.0 log intervals.
- Log micro-stages: UDC unbound, ep0 closed, gadget removed, host command accepted, actual USB0
  car interface claimed. Log boot ID and uptime.
- `usb_diag` captures cached USB sysfs topology, extcon/UDC/mode, last kernel/journal lines into
  `/boot/CP2AA-USB.log` and `/data/logs/CP2AA-USB.log` at early boot and host handover/error.
  It never reads live USB string descriptors (`lsusb -v` is avoided).
- Image build release manifest derives its version from Cargo.toml; verify-rom.sh accepts version
  as third argument, e.g. `bash scripts/verify-rom.sh IMAGE.img /work 0.3.1`.

93 tests and clippy -D warnings passed on the final source, including the early-cancellation guard.
ARM64 cross-build completed. OTA: `dist/cp2aa-v0.3.1-OTA.zip`, or the direct upload binary
`dist/cp2aa-daemon-v0.3.1`. Daemon SHA256:
`833ad57f918f8448beb52fb594dd1f660436cbb56c61e2caad1bde0d94fb4b2e`.
Full ROM: `dist/OPi-CP2AA-v0.3.1-MG3-test-Zero2-20261118.img`, also `.img.xz`;
hashes in `dist/OPi-CP2AA-v0.3.1-SHA256SUMS.txt`.
Read-only image verification passed and QEMU executed `cp2aa-daemon 0.3.1` from the image.
Logs: `dist/rom-v0.3.1-build.log`, `dist/rom-v0.3.1-verification.log`.
Armbian kernel remains 6.12.58. Its moving firmware source resolved to
db8cc456dad5ad511b04f8a5130acda392cad20b in this build (previous build bf5f7a802b8e1998e6bf95daed5ea965441af83d).
**Do not treat v0.3.1 as hardware-proven until the owner returns new MG3 logs.**
The full Android Auto bridge remains incomplete as recorded below. User said continue here;
only hand off to Gemini if context becomes low, keeping this document current.

For this bug, OTA is sufficient on v0.3.0: core changes are in the daemon. Update on stable desk
power, check Web UI version 0.3.1, then test in MG3. Full ROM is an alternative for a fresh SD.
OTA keeps /data settings; reflashing a full image replaces the SD filesystem layout. Neither update
has been written to the user's E: card by the assistant. Next evidence needed: CP2AA-CARPLAY.log
and CP2AA-USB.log, plus whether the screen/icon changes and when the observed reset happens.

---

## Current continuation: v0.3.0, 2026-11-18

### Full ROM delivered in the follow-up build

New image: `dist/OPi-CP2AA-v0.3.0-MG3-test-Zero2-20261118.img` (1536 MiB),
also compressed as `.img.xz`; hashes in `dist/OPi-CP2AA-v0.3.0-SHA256SUMS.txt`.
Built with Armbian kernel 6.12.58, UWE5622 enabled. Fresh /data gets
`CP2AA_ARGS=--test-pattern` from the image default. `/boot` is remounted writable before daemon
startup so power resets before the 20-second self-test still leave the early USB handshake log.
`cp2aa-car-test export` is installed on-board. curl and iputils-ping are explicit image packages.

The compressed stream passed xz integrity validation. Both image partitions were mounted read-only;
daemon/ctl hashes match the release files, and QEMU executed the daemon from the image and printed
`cp2aa-daemon 0.3.0`. Verified UWE5622/UAC1 modules, boot overlay, enabled services, test defaults,
release manifest and early log remount. Evidence: `dist/rom-v0.3.0-build.log` and
`dist/rom-v0.3.0-verification.log`. These are image checks, not a board boot or MG3 acceptance test.

**The sections below this update describe the previous v0.2 implementation and are historical.**
The owner wants Android -> Orange Pi Zero 2 -> MG3, and specifically a real phone-side handshake.
No board or MG3 was reachable in this continuation: the PC was on Room311; the owner asked to
finish the candidate code first and will export car logs or provide the SD card afterwards.

Implemented in v0.3:

- Four USB configurations, kernel UAC1 before HID in config 2, generated 208-byte HID report,
  all four FunctionFS ep0s held open and polled together. Capability 0x53 now returns 01000000.
- Complete gadget removal before host handover; MUSB OTG-state readback (a_*/b_idle/b_peripheral),
  bounded USB enumeration polling, controller-scoped iAP2 discovery.
- Identification then authentication; Ready requires both, fragmented control/certificate assembly,
  negotiated retransmission, stable SYN retry sequence, common post-auth subscriptions.
- iAP2 transport remains serviced after Ready. It no longer sets the shared shutdown flag on success.
- Legacy RTSP **client** to the car, rather than the old incorrect RTSP server: scoped IPv6 neighbour
  discovery, _carplay-ctrl advertisement on the NCM address, timing, event channel, RECORD,
  modesChanged, screen SETUP, separate video connection, SHA-512-derived AES-CTR video,
  codec configuration and three keepalive channels. No pixel decoding or re-encoding.
- Version/stage/error telemetry; persistent handshake logs in /data/logs and /boot; actual daemon
  service restart for soft USB reset; scripts/car-test.sh and Windows car-test/export-logs commands.

Validation: 92 unit/integration tests pass; clippy -D warnings passes. The loopback head-unit test
checks actual TCP session ordering, separate ports and decryption of an embedded IDR frame.
Cross-build targets aarch64 GNU/glibc 2.36. See docs/MG3_TESTING.md for installation and evidence.
Cached kernel .config confirms UAC1 module and CONFIG_USB_CONFIGFS_F_UAC1=y already existed.

**Not verified:** FunctionFS bind with this multi-config layout on MUSB; MG3 role switch,
identification/authentication, NCM enumeration and any visible screen. Reference behaviour was from
another head-unit family, not evidence about the MG3. Prior claims about a definitive cause of the
power cycles are hypotheses until measured on this car.

**Still incomplete:** actual Android Auto TLS/protobuf session runner and daemon wiring, AA audio,
touch/key return to Android, wireless bootstrap; robust AirPlay mode-borrow/return handling,
receiver-specific pairing fallback, dynamic video source dimensions, reconnect supervision and
MG3-specific kernel NCM quirks if needed. Events are currently logged and acknowledged.
The legacy media path assumes the receiver supports et=1. A rejected RTSP status is surfaced as an
error; there is no fabricated success. For a full image use the explicitly versioned OPi-CP2AA-v0.3.0
file above; the older generic Armbian raw image may still be present alongside it.

---

*Last updated: 2026-11-18. Written as a handoff for whoever continues this work.*

This document records the **current state**, everything **verified on real hardware**, the **fixes made**, the
**blocker that stops wired CarPlay**, and **where to go next**. Read `docs/ARCHITECTURE.md` and
`docs/DEBUGGING_GUIDE.md` alongside it.

---

## 1. What the project is

Custom Armbian OS image + Rust daemon for an **Orange Pi Zero 2 (Allwinner H616)** to bring **Android Auto**
to a **2019 MG3 head unit that only supports wired Apple CarPlay**. The board is meant to:

- **(a) CarPlay target** — present the iPhone USB identity (`05ac:12a8`) to the MG3 over USB0 (Type-C) so the
  head unit starts a CarPlay session, then bridge the car's screen/audio/touch.
- **(b) Android Auto sink** — accept Android Auto from the user's Android phone (AOA2 over USB-A, or wireless
  over the 5GHz AP / BT) and feed it into the CarPlay session.

It is the owner's **own car, board and phone** (personal interoperability).

---

## 2. Current state — what WORKS (verified on real hardware 2026-11-18)

- ✅ **OS image builds and boots.** Armbian, kernel `6.12.58 sunxi64 current`, with the uwe5622 (AW859A)
  Wi-Fi/BT driver. `make build-image` (~20 min). Output in `dist/*.img.xz`; flash the decompressed `.img`
  (balenaEtcher choked on the `.xz`; `xz -dk` then flash the raw `.img`).
- ✅ **Wi-Fi AP `OPi-CP2AA`** comes up at **192.168.50.1** (pw `88888888`). Currently **2.4 GHz ch6**
  (`hw_mode=g`) — see note in §4; switch back to 5 GHz via `/data/wifi.conf` once confirmed.
- ✅ **Daemon runs**: Web UI on `:80` (`http://192.168.50.1`), live WebSocket log, **OTA upload**
  (`/api/ota`, validates aarch64 ELF — deploy a new daemon with no reflash), **log bundle** download, and a
  boot-time **self-test** that writes `/boot/CP2AA-DIAG.txt` (FAT, readable from Windows).
- ✅ **CarPlay USB gadget binds**: bring-up now passes `MountConfigfs → CreateGadget → OpenEndpoint0 →
  BindUdc`; the gadget `05ac:12a8` binds to the UDC `musb-hdrc.4.auto`. (configfs tree shows
  `cp2aa-carplay` with `functions/ffs.iap2`, idVendor/idProduct, UDC.)
- ✅ **force-peripheral makes the board visible to the MG3** — after this, the MG3 *reacts* to the board
  (see blocker §3).

---

## 3. Current state — the BLOCKER (wired CarPlay does not complete)

**Symptom:** With the board plugged into the MG3, the MG3 shows the **Apple CarPlay tile greyed/disabled**,
the daemon sits at stage **`AwaitRoleSwitch`**, and after ~15 s the **board power-cycles in a loop** (boots
fully — Wi-Fi briefly appears — then the MG3 resets the port; confirmed **not** a power-supply problem: the
MG3 port charges a phone fine, and the board is rock-stable on a wall charger).

**Root cause (from research, see §6):** Our USB gadget is **too minimal**. A real wired-CarPlay head unit
only advances to CarPlay when the attached device **convincingly presents as a full iPhone** (a specific
multi-configuration USB identity, including a HID interface) **and completes Apple's device
identification + authentication handshake**. A bare single-interface iAP2 gadget like ours **never receives
the role switch** — the head unit waits, times out, and resets the port. That is the loop.

**This is the "impersonate an iPhone + pass the head unit's authentication" layer.** It was deliberately
**not implemented in that initial session** (see §7). Everything up to and including the gadget bind was done; the
CarPlay handshake itself was the remaining work at that time (§6).

---

## 4. Build walls solved (keep these — all baked into the repo)

The Armbian image build hit six environment/config walls on Docker Desktop / WSL2. All fixed; see
`os-image/config/userpatches/config-opi-cp2aa.conf`, `lib.config`, and the `Makefile`:

1. `KERNEL_BTF="no"` — low-RAM (<8 GB) builders can't do the BTF link step.
2. **Do NOT ship a full `linux-<family>.config`** — Armbian uses it as the WHOLE config and drops uwe5622.
   Instead `lib.config` adds only the missing options (USB_NET_CDC_NCM, USB_ROLE_SWITCH,
   IPV6_MULTIPLE_TABLES, OVERLAY_FS, …) via the `custom_kernel_config` hook (names without `CONFIG_`).
3. `KERNEL_GIT="shallow"` + pre-seed the ~330 MB shallow kernel gitball into the cache volume (the multi-GB
   oras pull fails behind Docker NAT).
4. `-e COLUMNS=160` — Armbian's `patching.py` dies on `int("")` otherwise.
5. `-e CONTAINER_COMPAT=yes -v /dev:/tmp/dev:ro` — so Armbian can mknod loop-partition nodes
   (WSL2/Docker doesn't materialize `/dev/loopXpY`).
6. **`EXTRAWIFI="yes"` is MANDATORY.** Armbian gates the in-tree uwe5622 driver patch behind EXTRAWIFI.
   With `"no"` the build logs *"Skipping drivers patch hash for kernel due to EXTRAWIFI=no"*,
   `CONFIG_SPRDWL_NG` vanishes, `sprdwl_ng` is never built, `aw859a-wifi.service` fails, **and wlan0 never
   appears → no Wi-Fi/BT at all.** This was the original "no Wi-Fi on real hardware" bug.

> On Windows Git Bash, run the `docker run` for the image build with `MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'`
> or `/dev` is mangled to `C:\Program Files\Git\dev`.

---

## 5. Daemon changes made this session (all in `crates/`)

All shipped via **Web UI OTA** (no reflash). 79 unit tests pass; clippy clean (`-D warnings`); aarch64
cross-build via `opi-cp2aa-cross` Docker image.

- `carplay-target/src/gadget.rs` — `ensure_configfs()` made idempotent: only mount `/sys/kernel/config` when
  it is not already a mountpoint, tolerate EBUSY, modprobe `libcomposite` (fixed **MountConfigfs EBUSY os
  err 16**).
- `carplay-target/src/ffs.rs` — `mount_functionfs()` tolerates EBUSY.
- `carplay-target/src/bringup.rs` — **mount FunctionFS *after* `create()`** (the `ffs.iap2` instance only
  exists then; fixed **ENODEV os err 19**). Added **force-peripheral after BindUdc** (`role::discover()` +
  `set_role(Peripheral)`; the Type-C has no ID/VBUS detect so `dr_mode="otg"` never enters peripheral on its
  own → UDC stayed `not attached` → MG3 saw nothing). Added **verbose ep0 logging** (every setup/event).
  Added **`carplog()` → `/boot/CP2AA-CARPLAY.log`** (FAT, flushed each line, survives the MG3 power-cycle).
  Role-switch timeout raised to 600 s for observation.
- `cp2aa-daemon/src/diag.rs` — log bundle now also captures `udc state`, gadget UDC binding, usb role, and a
  `musb role/mode knobs` dump.
- A few pre-existing clippy nits fixed (toolchain surfaced them).

**Key diagnostic facts captured on hardware:** `udc state = not attached` before force-peripheral;
`/sys/class/usb_role/` is **empty** (no usb_role interface registered on this board/kernel); the DT overlay
`sun50i-h616-opi-zero2-carplay-otg.dts` sets `dr_mode="otg"` + `usb-role-switch` but the switch never
registers. A continuer may need `dr_mode="peripheral"` in the DT overlay (needs an image reflash) if no
runtime role/mode knob works — check `/boot/CP2AA-CARPLAY.log` for the `forced peripheral via …` line to see
what knob (if any) was found.

---

## 6. Historical notes: What wired CarPlay requires

Researched 2026-11-18. Key wired CarPlay protocol notes:

- The full wired CarPlay USB handshake comprises device-phase multi-config descriptors, vendor control requests (`0xC0/0x53`, `0x40/0x51`) triggering the role switch, and host-phase iAP2 / CDC-NCM / AirPlay + session timers.

Key architectural facts:

- **No MFi chip / no Apple secret is needed on the iPhone side.** In wired CarPlay the **car holds the MFi
  coprocessor and performs the authentication**; the iPhone side is a *blind verifier* that accepts the
  car's certificate without checking it. **FairPlay is never invoked on this path** — CarPlay runs over
  plaintext RTSP (`et=1`, legacy receiver, no `fp-setup`).
- The head unit only sends the role switch after the device presents as a **full multi-configuration iPhone
  (including a HID interface)** and answers Apple's device-capability/identification control requests. A
  minimal iAP2-only gadget does **not** work. (This was the §3 blocker.)
- **Hardware controller differences:** Reference `dwc3`/RK3588 platforms differ completely from our board's
  **H616 (`musb`)**: Type-C PHY routing, `usb_role` / `mode` sysfs, and `cdc_ncm` timing all had to be engineered
  specifically for Allwinner H616 `musb` (`v0.3.3`–`v0.5.7` later solved and proved every piece on hardware).

---

## 7. Historical options & early session notes

The initial session focused on OS bring-up and diagnostics rather than the full USB CarPlay stack, which was
subsequently implemented cleanly across `v0.3.x`–`v0.5.7`:

1. Commercial **CarPlay "AI Box"** hardware exists as a closed-source alternative.
2. **RK3588** boards (`dwc3`) were a theoretical alternative hardware path.
3. **Orange Pi Zero 2 (`H616/musb`)** became the primary platform once `crates/carplay-target` implemented the
   clean-room `musb` host role switch, full-duplex iAP2, and AirPlay `210.81` stack.

---

## 8. Repo map (historical snapshot)

- `crates/carplay-target` — USB OTG gadget, FunctionFS/ep0, iAP2 (link/control/session), AirPlay
  (RTSP/video/audio/hid), role switch, netif isolation, bring-up state machine, H.264 Annex-B/AVCC framing.
- `crates/aa-sink` — Android Auto sink: AOA2 handshake, TLS 1.2, transport framing/reassembly.
- `crates/bridge-core` — zero-copy video ring, input (touch/key) mapping.
- `crates/cp2aa-daemon` — axum Web UI, WebSocket logs, OTA, log bundle, diag, config, state, carplay session
  driver, `cp2aa-ctl`, Standby HUD.
- `os-image/` — Armbian userpatches (board config, `lib.config` kernel hook, `customize-image.sh`), DT
  overlay, rootfs overlay (hostapd/dnsmasq/systemd units/scripts), `build.sh`.
- `docker/` — `Dockerfile.cross` (rust+zig cross image), `Dockerfile.armbian` (Armbian builder).
- `Makefile` — `cross-image`, `check`, `test`, `lint`, `build-daemon`, `build-image`, `deploy-ota`, `ssh`,
  `logs`.
- `docs/ARCHITECTURE.md`, `docs/DEBUGGING_GUIDE.md`, `docs/MG3_TESTING.md`, `docs/PHASE2_ROADMAP.md`.
- `dist/` — local build output directory (gitignored).

## 9. How to operate (quick)

- Build daemon: `make build-daemon` (cross aarch64). Build image: `make build-image` (see §4 Windows note).
- Flash: decompress `dist/*.img.xz` (`xz -dk`), flash the `.img` with balenaEtcher.
- First boot: creates `/data`, Wi-Fi `OPi-CP2AA`/`88888888` at 192.168.50.1, `ssh root@192.168.50.1`
  (pw `cp2aa`), Web UI `http://192.168.50.1`.
- Deploy a new daemon without reflash: Web UI → OTA binary → `cp2aa-daemon` → Upload & restart.
- Mode: `/boot/cp2aa-mode.txt` = `carplay` | `dev` (FAT, editable from Windows).
- On-car logs without a console: `/boot/CP2AA-DIAG.txt` (boot self-test) and `/boot/CP2AA-CARPLAY.log`
  (live CarPlay bring-up) — both on the FAT partition, readable from Windows after pulling the card.
