# ASIO Bridge Architecture & Integration Notes

## 1. Modified Layers in BlueCaster

1. **`audio-capture` (`crates/audio/audio-capture`)**
    - Added `asio_bridge.rs` implementing a lock-free ring buffer reader over Windows Shared Memory (`MAGIC v2`, monotonic `u64` frame cursors, supporting `I16`, `I32`, and `F32`).
    - Registered `Source::AsioBridge` with `opens_here = true` so capture runs directly inside `bluecaster-core` without `session_host` IPC overhead.
    - Added `Sink::queue_depth()` to expose downstream packet queue pressure.

2. **`pipeline` (`crates/processing/pipeline`)**
    - Added `CaptureInput::queue_depth()` forwarding `MediaSink` queue depth to Shared Memory (`W_QUEUE_DEPTH`).

3. **`core` (`crates/app/core`)**
    - Added `"asio_bridge" => SourceRequest::AsioBridge` parsing in `profiles.rs` and excluded `AsioBridge` from Windows volume tracking/muting (`broadcast_volume.rs`, `volume_sync.rs`, `stream.rs`).
    - Implemented bit-transparent DSP bypass (`bypass_dsp = true`: disables `media_eq`, `crossfeed`, `mix`, `mute`, `swap`, `map`) across initial startup, pipeline restarts, and live codec swaps (`swap_encoder`).
    - Published active codec sample rate and bit depth (`W_DEVICE_RATE`, `W_DEVICE_BITS`) to Shared Memory via `publish_codec_format`.
    - Added seamless local `Pipeline` restart (`restart_pipeline` via `Pipeline::stop_at` RTP continuation) when switching into or out of `AsioBridge` (`bypass_changed`), toggling DSP immediately without dropping the Bluetooth link.

4. **`ui-model` (`crates/app/ui-model`)**
    - Added **ASIO Bridge (Bit-Transparent)** to the UI capture source selector (`devices.rs`, `stream.rs`).

5. **`tools` (`tools/test_asio_bridge_timer.py`)**
    - Verified 10 ms reference PCM generator using high-resolution kernel timers and ring telemetry.

---

## 2. Key Engineering Findings & Clocking Rules

- **Single Clock Domain (Host PC Master Clock):** A USB Bluetooth HCI dongle is a packet-based radio transport, not an isochronous UAC audio interface. Its crystal clocks only the USB controller and 2.4 GHz RF synthesizer. Both the media player and `encode_thread` are paced by the host motherboard clock.
- **Drift-Free Pacing (One-Shot Absolute Time):** Periodic `SetWaitableTimer` accumulates phase drift and causes periodic underruns. The ASIO worker thread must use `CreateWaitableTimerExW` (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) paired with `GetSystemTimePreciseAsFileTime` (100 ns units), arming single-shot waits (`lPeriod = 0`) against a strict grid (`next_due += period_100ns`) with a ~60 ms pre-fill cushion.
- **Windows Page Alignment (4096 Bytes):** `CreateFileMappingW` rounds mapping sizes up to a 4 KB page boundary (e.g., `512 + 528384 = 528896` bytes = 129 pages, yielding `65984` stereo `I32` frames). Both producer and consumer must compute the wrap boundary from the exact mapped region size (`VirtualQuery` or page-aligned size) to prevent wrap-around clicks.
- **Seamless DSP Switching:** Toggling `bypass_dsp` requires a local `Pipeline` restart with RTP timestamp continuation (`Pipeline::stop_at`) so EQ/mixer state updates cleanly without audio glitches or Bluetooth reconnection.

---

## 3. Shared Memory IPC Contract (`Local\BlueCasterAsioBridge`)

- **Shared Memory Name:** `Local\BlueCasterAsioBridge`
- **Data Event Name:** `Local\BlueCasterAsioEvent` (auto-reset event signaled after advancing `W_WRITE_POS`)
- **Magic (`W_MAGIC`):** `0x4243_4153_494F_0002` (`"BCASIO\0\2"`)
- **Header Layout (64-bit atomics in the first 512 bytes):**
    - `0` (`W_MAGIC`): Protocol magic (Producer -> Core)
    - `1` (`W_RATE`): Stream sample rate in Hz (Producer -> Core)
    - `2` (`W_CHANNELS`): Channel count, 1..=8 (Producer -> Core)
    - `3` (`W_FORMAT`): Sample format: `1 = I16`, `2 = I32`, `3 = F32` (Producer -> Core)
    - `4` (`W_GENERATION`): Monotonic stream generation counter; increment triggers pipeline restart (Producer -> Core)
    - `5` (`W_WRITE_POS`): Monotonic written frame index (Producer -> Core)
    - `6` (`W_READ_POS`): Monotonic read frame index (Core -> Producer)
    - `7` (`W_DEVICE_RATE`): Active Bluetooth codec sample rate in Hz (Core -> Producer)
    - `8` (`W_DEVICE_BITS`): Active Bluetooth codec bit depth: `16` or `24` (Core -> Producer)
    - `9` (`W_CORE_READY`): `1` when BlueCaster stream is active, `0` when stopped (Core -> Producer)
    - `10` (`W_QUEUE_DEPTH`): Downstream `MediaSink` packet queue depth (Core -> Producer)
