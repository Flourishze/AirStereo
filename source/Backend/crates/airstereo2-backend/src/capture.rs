use airplay_core::{AirPlayError, Result, SampleRate};
use airplay_resampler::StereoResampler;
use crossbeam_channel::Sender;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wasapi::{DeviceCollection, Direction, SampleType, StreamMode, WaveFormat};

#[cfg(windows)]
mod capture_rt {
    const AVRT_PRIORITY_CRITICAL: i32 = 2;
    const THREAD_PRIORITY_HIGHEST: i32 = 2;

    #[link(name = "avrt")]
    extern "system" {
        fn AvSetMmThreadCharacteristicsW(task_name: *const u16, task_index: *mut u32) -> isize;
        fn AvSetMmThreadPriority(avrt_handle: isize, priority: i32) -> i32;
        fn AvRevertMmThreadCharacteristics(avrt_handle: isize) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(thread: isize, priority: i32) -> i32;
    }

    pub struct CaptureMmcssGuard {
        avrt_handle: isize,
    }

    impl CaptureMmcssGuard {
        pub fn enter_pro_audio() -> Self {
            let task_utf16: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
            let mut task_index: u32 = 0;
            let handle =
                unsafe { AvSetMmThreadCharacteristicsW(task_utf16.as_ptr(), &mut task_index) };
            if handle != 0 {
                unsafe {
                    AvSetMmThreadPriority(handle, AVRT_PRIORITY_CRITICAL);
                }
            } else {
                unsafe {
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
            }
            Self { avrt_handle: handle }
        }
    }

    impl Drop for CaptureMmcssGuard {
        fn drop(&mut self) {
            if self.avrt_handle != 0 {
                unsafe {
                    AvRevertMmThreadCharacteristics(self.avrt_handle);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod capture_rt {
    pub struct CaptureMmcssGuard;
    impl CaptureMmcssGuard {
        pub fn enter_pro_audio() -> Self {
            Self
        }
    }
}

/// Windows WASAPI loopback capture feeding interleaved stereo f32 frames at `target_rate` (44.1 kHz or 48 kHz).
pub struct WasapiLoopbackCapture {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiLoopbackCapture {
    pub fn start_loopback(
        device_id: Option<String>,
        target_rate: SampleRate,
        tx: Sender<Vec<f32>>,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = stop.clone();

        let handle = std::thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || {
                let _mmcss = capture_rt::CaptureMmcssGuard::enter_pro_audio();
                let mut consecutive_errs: u32 = 0;
                while !stop_c.load(Ordering::Relaxed) {
                    match run_capture_loop(device_id.as_deref(), target_rate, &tx, &stop_c) {
                        Ok(()) => break,
                        Err(e) => {
                            if stop_c.load(Ordering::Relaxed) {
                                break;
                            }
                            consecutive_errs = consecutive_errs.saturating_add(1);
                            tracing::warn!(
                                "WASAPI capture loop interrupted (attempt {}): {e}; retrying...",
                                consecutive_errs
                            );
                            let backoff_ms = (100u64 * consecutive_errs as u64).min(1000);
                            std::thread::sleep(Duration::from_millis(backoff_ms));
                        }
                    }
                }
            })?;

        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WasapiLoopbackCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn select_render_device(device_id: Option<&str>) -> Result<wasapi::Device> {
    if let Some(want) = device_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(col) = DeviceCollection::new(&Direction::Render) {
            if let Ok(count) = col.get_nbr_devices() {
                for i in 0..count {
                    if let Ok(dev) = col.get_device_at_index(i) {
                        let id_match = dev.get_id().ok().as_deref() == Some(want);
                        let name_match = dev
                            .get_friendlyname()
                            .ok()
                            .map(|n| n.eq_ignore_ascii_case(want))
                            .unwrap_or(false);
                        if id_match || name_match {
                            tracing::info!("Selected requested WASAPI render device: {want}");
                            return Ok(dev);
                        }
                    }
                }
            }
        }
        tracing::warn!(
            "Requested WASAPI device '{want}' not found; falling back to default render device"
        );
    }
    wasapi::get_default_device(&Direction::Render)
        .map_err(|e| AirPlayError::Audio(format!("WASAPI get_default_device failed: {e}")))
}

fn run_capture_loop(
    device_id: Option<&str>,
    target_rate: SampleRate,
    tx: &Sender<Vec<f32>>,
    stop: &Arc<AtomicBool>,
) -> Result<()> {
    let _ = wasapi::initialize_mta();
    let device = select_render_device(device_id)?;
    let mut audio_client = device
        .get_iaudioclient()
        .map_err(|e| AirPlayError::Audio(format!("WASAPI get_iaudioclient failed: {e}")))?;
    let mix_fmt = audio_client
        .get_mixformat()
        .map_err(|e| AirPlayError::Audio(format!("WASAPI get_mixformat failed: {e}")))?;
    let src_rate = mix_fmt.get_samplespersec();
    let desired = WaveFormat::new(32, 32, &SampleType::Float, src_rate as usize, 2, None);
    let (def_time, _min_time) = audio_client
        .get_device_period()
        .map_err(|e| AirPlayError::Audio(format!("WASAPI get_device_period failed: {e}")))?;
    // Shared-mode loopback must use a generous ring buffer (>= 100 ms, exact multiple of default
    // engine period) so OS scheduling jitter never overflows the ring buffer or splits wraparound
    // packets. Larger capture buffer duration does NOT add latency in event-driven mode because
    // WASAPI still signals `h_event` once per engine period (~10 ms).
    let period_hns = def_time.max(100_000);
    let buffer_duration_hns = (period_hns * 10).max(1_000_000);
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns,
    };
    audio_client
        .initialize_client(&desired, &Direction::Capture, &mode)
        .map_err(|e| AirPlayError::Audio(format!("WASAPI initialize_client failed: {e}")))?;
    let actual_buf_frames = audio_client.get_buffer_size().unwrap_or(0);
    let h_event = audio_client
        .set_get_eventhandle()
        .map_err(|e| AirPlayError::Audio(format!("WASAPI event handle failed: {e}")))?;
    let capture_client = audio_client
        .get_audiocaptureclient()
        .map_err(|e| AirPlayError::Audio(format!("WASAPI capture client failed: {e}")))?;
    audio_client
        .start_stream()
        .map_err(|e| AirPlayError::Audio(format!("WASAPI start_stream failed: {e}")))?;

    let mut resampler = StereoResampler::new(src_rate, target_rate)?;
    let mut raw_buf = std::collections::VecDeque::with_capacity(48_000 * 8);
    let block_align = desired.get_blockalign() as usize;
    tracing::info!(
        "WASAPI loopback capture started: {} Hz -> {} Hz (block_align={}, buffer_frames={})",
        src_rate,
        target_rate.hz(),
        block_align,
        actual_buf_frames
    );

    let mut seen_first_packet = false;
    let mut discont_count: u64 = 0;
    let mut last_discont_log = Instant::now() - Duration::from_secs(10);
    let mut channel_drop_count: u64 = 0;
    let mut last_drop_log = Instant::now() - Duration::from_secs(10);

    while !stop.load(Ordering::Relaxed) {
        let _ = h_event.wait_for_event(20);

        // Always drain EVERY queued WASAPI packet in a loop per MSDN `GetNextPacketSize` contract.
        // Reading only one packet per wakeup leaves wraparound/jitter backlog permanently wedged in
        // WASAPI's ring buffer, triggering continuous `DATA_DISCONTINUITY` frame drops (~25% loss).
        let mut drained_packets = 0u32;
        loop {
            let next_frames = match capture_client.get_next_packet_size() {
                Ok(Some(n)) => n,
                Ok(None) => 0,
                Err(e) => {
                    let _ = audio_client.stop_stream();
                    return Err(AirPlayError::Audio(format!(
                        "WASAPI get_next_packet_size failed: {e}"
                    )));
                }
            };
            if next_frames == 0 {
                break;
            }
            let prev_len = raw_buf.len();
            let flags = match capture_client.read_from_device_to_deque(&mut raw_buf) {
                Ok(f) => f,
                Err(e) => {
                    let _ = audio_client.stop_stream();
                    return Err(AirPlayError::Audio(format!(
                        "WASAPI read_from_device_to_deque failed: {e}"
                    )));
                }
            };
            if flags.silent && raw_buf.len() > prev_len {
                // MSDN: when AUDCLNT_BUFFERFLAGS_SILENT is set, buffer memory must be treated as
                // silence and its actual byte values ignored (may contain uninitialized data).
                for b in raw_buf.iter_mut().skip(prev_len) {
                    *b = 0;
                }
            }
            if flags.data_discontinuity && seen_first_packet {
                discont_count = discont_count.saturating_add(1);
                if last_discont_log.elapsed() >= Duration::from_secs(2) {
                    last_discont_log = Instant::now();
                    tracing::warn!(
                        "WASAPI loopback data discontinuity observed (total={})",
                        discont_count
                    );
                }
            }
            seen_first_packet = true;
            drained_packets += 1;
            if drained_packets >= 64 {
                break;
            }
        }

        if raw_buf.len() < block_align {
            continue;
        }
        let avail_bytes = (raw_buf.len() / block_align) * block_align;
        let bytes: Vec<u8> = raw_buf.drain(..avail_bytes).collect();
        let mut f32_samples = Vec::with_capacity(bytes.len() / 4);
        for chunk in bytes.chunks_exact(4) {
            let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            f32_samples.push(if v.is_finite() { v } else { 0.0 });
        }
        if let Ok(resampled) = resampler.process_interleaved(&f32_samples) {
            if !resampled.is_empty() && tx.try_send(resampled).is_err() {
                channel_drop_count = channel_drop_count.saturating_add(1);
                if last_drop_log.elapsed() >= Duration::from_secs(2) {
                    last_drop_log = Instant::now();
                    tracing::warn!(
                        "WASAPI capture -> streamer channel full; dropped chunk (total={})",
                        channel_drop_count
                    );
                }
            }
        }
    }
    let _ = audio_client.stop_stream();
    Ok(())
}
