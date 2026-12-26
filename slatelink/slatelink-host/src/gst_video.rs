//! In-process GStreamer video pipeline loader (`dlopen`) for instant keyframe-on-request
//! and low-overhead per-stage latency telemetry without requiring `gstreamer1-devel` at build time.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{debug, info};

use crate::capture::{CaptureConfig, EncoderBackend};
use crate::retransmit::RtpRetransmit;

const GST_CLOCK_TIME_NONE: u64 = u64::MAX;
const GST_STATE_NULL: c_int = 1;
const GST_STATE_PLAYING: c_int = 4;
const GST_STATE_CHANGE_FAILURE: c_int = 0;
const GST_MESSAGE_EOS: c_uint = 1;
const GST_MESSAGE_ERROR: c_uint = 2;
const GST_PAD_PROBE_TYPE_BUFFER: c_uint = 16;
const GST_PAD_PROBE_TYPE_BUFFER_LIST: c_uint = 32;

/// Public, ABI-stable head of `GstMessage` (`GstMiniObject` + `type`), used to read the type
/// of a popped message without the `GST_MESSAGE_TYPE` macro.
#[repr(C)]
struct GstMessageHead {
    _gtype: usize,
    _refcount: c_int,
    _lockstate: c_int,
    _flags: c_uint,
    _copy: *const c_void,
    _dispose: *const c_void,
    _free: *const c_void,
    _priv_uint: c_uint,
    _priv_pointer: *const c_void,
    msg_type: c_uint,
}
const GST_PAD_PROBE_OK: c_int = 1;

#[repr(C)]
struct GError {
    _domain: u32,
    _code: i32,
    message: *const c_char,
}

type GstInitCheckFn = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char, *mut *mut GError) -> c_int;
type GstParseLaunchvFn = unsafe extern "C" fn(*mut *const c_char, *mut *mut GError) -> *mut c_void;
type GstElementSetStateFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type GstElementGetStateFn = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int, u64) -> c_int;
type GstElementSendEventFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type GstPipelineGetBusFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type GstBinGetByNameFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type GstElementGetStaticPadFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type GstPadProbeCb = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> c_int;
type GstPadProbeInfoGetBufferFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type GstBufferPeekMemoryFn = unsafe extern "C" fn(*mut c_void, c_uint) -> *mut c_void;
type GstBufferGetSizeFn = unsafe extern "C" fn(*mut c_void) -> usize;
type GstBufferExtractFn = unsafe extern "C" fn(*mut c_void, usize, *mut c_void, usize) -> usize;
type GDestroyNotify = Option<unsafe extern "C" fn(*mut c_void)>;
type GstPadAddProbeFn = unsafe extern "C" fn(*mut c_void, c_uint, GstPadProbeCb, *mut c_void, GDestroyNotify) -> c_ulong;
type GstBusTimedPopFilteredFn = unsafe extern "C" fn(*mut c_void, u64, c_uint) -> *mut c_void;
type GstBusPopFilteredFn = unsafe extern "C" fn(*mut c_void, c_uint) -> *mut c_void;
type GstMessageParseErrorFn = unsafe extern "C" fn(*mut c_void, *mut *mut GError, *mut *mut c_char);
type GstObjectUnrefFn = unsafe extern "C" fn(*mut c_void);
type GstMiniObjectUnrefFn = unsafe extern "C" fn(*mut c_void);
type GstUtilGetTimestampFn = unsafe extern "C" fn() -> u64;
type GstForceKeyUnitFn = unsafe extern "C" fn(u64, c_int, c_uint) -> *mut c_void;
type GErrorFreeFn = unsafe extern "C" fn(*mut GError);
type GFreeFn = unsafe extern "C" fn(*mut c_void);

#[derive(Clone, Copy)]
struct GstApi {
    init_check: GstInitCheckFn,
    parse_launchv: GstParseLaunchvFn,
    element_set_state: GstElementSetStateFn,
    element_get_state: GstElementGetStateFn,
    element_send_event: GstElementSendEventFn,
    pipeline_get_bus: GstPipelineGetBusFn,
    bin_get_by_name: GstBinGetByNameFn,
    element_get_static_pad: GstElementGetStaticPadFn,
    pad_add_probe: GstPadAddProbeFn,
    bus_timed_pop_filtered: GstBusTimedPopFilteredFn,
    bus_pop_filtered: GstBusPopFilteredFn,
    message_parse_error: GstMessageParseErrorFn,
    object_unref: GstObjectUnrefFn,
    mini_object_unref: GstMiniObjectUnrefFn,
    util_get_timestamp: GstUtilGetTimestampFn,
    probe_info_get_buffer: GstPadProbeInfoGetBufferFn,
    probe_info_get_buffer_list: GstPadProbeInfoGetBufferFn,
    util_set_object_arg: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char),
    pad_chain: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    buffer_ref: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    buffer_list_length: unsafe extern "C" fn(*mut c_void) -> c_uint,
    buffer_list_get: unsafe extern "C" fn(*mut c_void, c_uint) -> *mut c_void,
    buffer_peek_memory: GstBufferPeekMemoryFn,
    buffer_get_size: GstBufferGetSizeFn,
    buffer_extract: GstBufferExtractFn,
    video_event_new_upstream_force_key_unit: GstForceKeyUnitFn,
    error_free: GErrorFreeFn,
    g_free: GFreeFn,
}

unsafe impl Send for GstApi {}
unsafe impl Sync for GstApi {}

static GST_API: OnceLock<std::result::Result<GstApi, String>> = OnceLock::new();

unsafe fn dlopen_lib(names: &[&'static [u8]]) -> Result<*mut c_void> {
    for name in names {
        let handle = unsafe { libc::dlopen(name.as_ptr().cast(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if !handle.is_null() {
            return Ok(handle);
        }
    }
    anyhow::bail!("Could not load shared library {:?}", names[0]);
}

unsafe fn dlsym_fn<T: Copy>(lib: *mut c_void, sym: &'static [u8]) -> Result<T> {
    let ptr = unsafe { libc::dlsym(lib, sym.as_ptr().cast()) };
    if ptr.is_null() {
        let s = CStr::from_bytes_with_nul(sym).map(|c| c.to_string_lossy()).unwrap_or_default();
        anyhow::bail!("Missing symbol {s}");
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

fn load_gst_api() -> Result<&'static GstApi> {
    let res = GST_API.get_or_init(|| unsafe {
        let gst = match dlopen_lib(&[b"libgstreamer-1.0.so.0\0", b"libgstreamer-1.0.so\0"]) {
            Ok(h) => h,
            Err(e) => return Err(format!("{e:#}")),
        };
        let gst_video = match dlopen_lib(&[b"libgstvideo-1.0.so.0\0", b"libgstvideo-1.0.so\0"]) {
            Ok(h) => h,
            Err(e) => return Err(format!("{e:#}")),
        };
        let glib = match dlopen_lib(&[b"libglib-2.0.so.0\0", b"libglib-2.0.so\0"]) {
            Ok(h) => h,
            Err(e) => return Err(format!("{e:#}")),
        };

        macro_rules! load {
            ($lib:expr, $sym:expr) => {
                match dlsym_fn($lib, $sym) {
                    Ok(f) => f,
                    Err(e) => return Err(format!("{e:#}")),
                }
            };
        }

        let api = GstApi {
            init_check: load!(gst, b"gst_init_check\0"),
            parse_launchv: load!(gst, b"gst_parse_launchv\0"),
            element_set_state: load!(gst, b"gst_element_set_state\0"),
            element_get_state: load!(gst, b"gst_element_get_state\0"),
            element_send_event: load!(gst, b"gst_element_send_event\0"),
            pipeline_get_bus: load!(gst, b"gst_pipeline_get_bus\0"),
            bin_get_by_name: load!(gst, b"gst_bin_get_by_name\0"),
            element_get_static_pad: load!(gst, b"gst_element_get_static_pad\0"),
            pad_add_probe: load!(gst, b"gst_pad_add_probe\0"),
            bus_timed_pop_filtered: load!(gst, b"gst_bus_timed_pop_filtered\0"),
            bus_pop_filtered: load!(gst, b"gst_bus_pop_filtered\0"),
            message_parse_error: load!(gst, b"gst_message_parse_error\0"),
            object_unref: load!(gst, b"gst_object_unref\0"),
            mini_object_unref: load!(gst, b"gst_mini_object_unref\0"),
            util_get_timestamp: load!(gst, b"gst_util_get_timestamp\0"),
            probe_info_get_buffer: load!(gst, b"gst_pad_probe_info_get_buffer\0"),
            probe_info_get_buffer_list: load!(gst, b"gst_pad_probe_info_get_buffer_list\0"),
            util_set_object_arg: load!(gst, b"gst_util_set_object_arg\0"),
            pad_chain: load!(gst, b"gst_pad_chain\0"),
            buffer_ref: load!(gst, b"gst_buffer_ref\0"),
            buffer_list_length: load!(gst, b"gst_buffer_list_length\0"),
            buffer_list_get: load!(gst, b"gst_buffer_list_get\0"),
            buffer_peek_memory: load!(gst, b"gst_buffer_peek_memory\0"),
            buffer_get_size: load!(gst, b"gst_buffer_get_size\0"),
            buffer_extract: load!(gst, b"gst_buffer_extract\0"),
            video_event_new_upstream_force_key_unit: load!(
                gst_video,
                b"gst_video_event_new_upstream_force_key_unit\0"
            ),
            error_free: load!(glib, b"g_error_free\0"),
            g_free: load!(glib, b"g_free\0"),
        };

        let mut err: *mut GError = std::ptr::null_mut();
        let ok = (api.init_check)(std::ptr::null_mut(), std::ptr::null_mut(), &mut err);
        if ok == 0 {
            let msg = if !err.is_null() && !(*err).message.is_null() {
                CStr::from_ptr((*err).message).to_string_lossy().into_owned()
            } else {
                "gst_init_check failed".into()
            };
            if !err.is_null() {
                (api.error_free)(err);
            }
            return Err(msg);
        }
        Ok(api)
    });
    res.as_ref().map_err(|e| anyhow::anyhow!("{e}"))
}

unsafe fn take_gerror(api: &GstApi, err: *mut GError, fallback: &str) -> String {
    if err.is_null() {
        return fallback.to_string();
    }
    let msg = unsafe {
        if (*err).message.is_null() {
            fallback.to_string()
        } else {
            CStr::from_ptr((*err).message).to_string_lossy().into_owned()
        }
    };
    unsafe { (api.error_free)(err) };
    msg
}

#[derive(Clone, Copy)]
enum ProbeStage {
    SrcOut,
    QueueOut,
    EncIn,
    EncOut,
}

struct PerfWindow {
    last_src_ns: u64,
    last_q_out_ns: u64,
    last_enc_in_ns: u64,
    src_frames: u64,
    fresh: u64,
    q_out_frames: u64,
    enc_frames: u64,
    cap_gaps_us: Vec<u32>,
    conv_us: Vec<u32>,
    enc_us: Vec<u32>,
    period_start: Instant,
    forced_snapshot: u32,
}

impl PerfWindow {
    fn new() -> Self {
        Self {
            last_src_ns: 0,
            last_q_out_ns: 0,
            last_enc_in_ns: 0,
            src_frames: 0,
            fresh: 0,
            q_out_frames: 0,
            enc_frames: 0,
            cap_gaps_us: Vec::with_capacity(700),
            conv_us: Vec::with_capacity(700),
            enc_us: Vec::with_capacity(700),
            period_start: Instant::now(),
            forced_snapshot: 0,
        }
    }
}

struct PerfTracker {
    api: &'static GstApi,
    inner: Mutex<PerfWindow>,
    forced_keyframes: Arc<AtomicU32>,
    /// Frames out of the capture source, for the stall watchdog (lock-free).
    rate_limited: Arc<AtomicBool>,
    frames_seen: Arc<std::sync::atomic::AtomicU64>,
    /// Frames with new content: pipewiresrc's keepalive repeats re-send the previous buffer's
    /// memory, so a frame whose memory differs from the last one is a real compositor frame.
    real_frames: Arc<std::sync::atomic::AtomicU64>,
    last_mem: std::sync::atomic::AtomicUsize,
}

struct ProbeCtx {
    tracker: Arc<PerfTracker>,
    stage: ProbeStage,
}

fn summarize_us(samples: &mut [u32]) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    samples.sort_unstable();
    let sum: u64 = samples.iter().map(|&v| v as u64).sum();
    let avg = (sum as f64 / samples.len() as f64) / 1000.0;
    let p95 = samples[(samples.len() - 1) * 95 / 100] as f64 / 1000.0;
    let max = samples[samples.len() - 1] as f64 / 1000.0;
    (avg, p95, max)
}

unsafe extern "C" fn on_pad_buffer(
    _pad: *mut c_void,
    _info: *mut c_void,
    user_data: *mut c_void,
) -> c_int {
    let ctx = unsafe { &*(user_data as *const ProbeCtx) };
    let now = unsafe { (ctx.tracker.api.util_get_timestamp)() };
    if let Ok(mut w) = ctx.tracker.inner.lock() {
        match ctx.stage {
            ProbeStage::SrcOut => {
                ctx.tracker.frames_seen.fetch_add(1, Ordering::Relaxed);
                let api = ctx.tracker.api;
                let buf = unsafe { (api.probe_info_get_buffer)(_info) };
                if !buf.is_null() {
                    let mem = unsafe { (api.buffer_peek_memory)(buf, 0) } as usize;
                    if mem != 0 && ctx.tracker.last_mem.swap(mem, Ordering::Relaxed) != mem {
                        ctx.tracker.real_frames.fetch_add(1, Ordering::Relaxed);
                        w.fresh += 1;
                    }
                }
                w.src_frames += 1;
                if w.last_src_ns != 0 && now >= w.last_src_ns {
                    if w.cap_gaps_us.len() < 1200 {
                        let d = ((now - w.last_src_ns) / 1000).min(u32::MAX as u64) as u32;
                        w.cap_gaps_us.push(d);
                    }
                }
                w.last_src_ns = now;
            }
            ProbeStage::QueueOut => {
                // Drop only raw frames before conversion, never interdependent HEVC frames.
                if ctx.tracker.rate_limited.load(Ordering::Relaxed)
                    && now.saturating_sub(w.last_q_out_ns) < 29_000_000 {
                    return 0; // GST_PAD_PROBE_DROP, approximately 30 fps on a 60 Hz display
                }
                w.q_out_frames += 1;
                w.last_q_out_ns = now;
            }
            ProbeStage::EncIn => {
                if w.last_q_out_ns != 0 && now >= w.last_q_out_ns && w.conv_us.len() < 1200 {
                    let d = ((now - w.last_q_out_ns) / 1000).min(u32::MAX as u64) as u32;
                    w.conv_us.push(d);
                }
                w.last_enc_in_ns = now;
            }
            ProbeStage::EncOut => {
                w.enc_frames += 1;
                if w.last_enc_in_ns != 0 && now >= w.last_enc_in_ns && w.enc_us.len() < 1200 {
                    let d = ((now - w.last_enc_in_ns) / 1000).min(u32::MAX as u64) as u32;
                    w.enc_us.push(d);
                }
                let elapsed = w.period_start.elapsed();
                if elapsed >= Duration::from_secs(5) && w.enc_frames > 0 {
                    let secs = elapsed.as_secs_f64();
                    let fps = w.enc_frames as f64 / secs;
                    let drops = w.src_frames.saturating_sub(w.q_out_frames);
                    let (cap_avg, cap_p95, cap_max) = summarize_us(&mut w.cap_gaps_us);
                    let (conv_avg, conv_p95, conv_max) = summarize_us(&mut w.conv_us);
                    let (enc_avg, enc_p95, enc_max) = summarize_us(&mut w.enc_us);
                    let total_forced = ctx.tracker.forced_keyframes.load(Ordering::Relaxed);
                    let forced_delta = total_forced.saturating_sub(w.forced_snapshot);
                    w.forced_snapshot = total_forced;
                    info!(
                        fps = format_args!("{fps:.1}"),
                        changed_buffer_fps = format_args!("{:.1}", w.fresh as f64 / secs),
                        frames = w.enc_frames,
                        drops,
                        forced_idr = forced_delta,
                        cap_gap_ms = format_args!("{cap_avg:.2}/{cap_p95:.2}/{cap_max:.2}"),
                        conv_ms = format_args!("{conv_avg:.2}/{conv_p95:.2}/{conv_max:.2}"),
                        enc_ms = format_args!("{enc_avg:.2}/{enc_p95:.2}/{enc_max:.2}"),
                        "Video pipeline stage timing (avg/p95/max ms)"
                    );
                    w.fresh = 0;
                    w.src_frames = 0;
                    w.q_out_frames = 0;
                    w.enc_frames = 0;
                    w.cap_gaps_us.clear();
                    w.conv_us.clear();
                    w.enc_us.clear();
                    w.period_start = Instant::now();
                }
            }
        }
    }
    GST_PAD_PROBE_OK
}

unsafe extern "C" fn destroy_probe_ctx(user_data: *mut c_void) {
    if !user_data.is_null() {
        drop(unsafe { Box::from_raw(user_data as *mut ProbeCtx) });
    }
}

struct RetransmitProbeCtx {
    api: &'static GstApi,
    retransmit: Arc<RtpRetransmit>,
}

/// Cache every outgoing RTP datagram just before `udpsink` sends it, so the tablet's NACKs can
/// be answered in a few milliseconds without touching the encode/capture path.
unsafe extern "C" fn on_retransmit_buffer(
    _pad: *mut c_void,
    info: *mut c_void,
    user_data: *mut c_void,
) -> c_int {
    let ctx = unsafe { &*(user_data as *const RetransmitProbeCtx) };
    let buf = unsafe { (ctx.api.probe_info_get_buffer)(info) };
    unsafe { cache_packet(ctx, buf) };
    GST_PAD_PROBE_OK
}

// rtph265pay sends fragmented NALs as lists. Each member is a separate UDP datagram.
unsafe extern "C" fn on_retransmit_list(
    pad: *mut c_void,
    info: *mut c_void,
    user_data: *mut c_void,
) -> c_int {
    let ctx = unsafe { &*(user_data as *const RetransmitProbeCtx) };
    let list = unsafe { (ctx.api.probe_info_get_buffer_list)(info) };
    if !list.is_null() {
        let count = unsafe { (ctx.api.buffer_list_length)(list) };
        if count > 8 {
            // Spread large Wi-Fi frames over at most 3 ms. Chain individual buffers
            // through the existing single-buffer probe (which also caches them).
            // gst_pad_chain takes ownership of each extra ref; DROP consumes the list.
            let start = Instant::now();
            let groups = (count - 1) / 8;
            let step = Duration::from_micros((3000 / groups).min(600) as u64);
            for i in 0..count {
                if i != 0 && i % 8 == 0 {
                    let delay = (step * (i / 8)).saturating_sub(start.elapsed());
                    if !delay.is_zero() { std::thread::sleep(delay); }
                }
                let buf = unsafe { (ctx.api.buffer_list_get)(list, i) };
                if unsafe { (ctx.api.pad_chain)(pad, (ctx.api.buffer_ref)(buf)) } < 0 {
                    break;
                }
            }
            return 0; // GST_PAD_PROBE_DROP
        }
        for i in 0..count {
            let buf = unsafe { (ctx.api.buffer_list_get)(list, i) };
            unsafe { cache_packet(ctx, buf) };
        }
    }
    GST_PAD_PROBE_OK
}

unsafe fn cache_packet(ctx: &RetransmitProbeCtx, buf: *mut c_void) {
    if !buf.is_null() {
        let size = unsafe { (ctx.api.buffer_get_size)(buf) };
        if (12..=2048).contains(&size) {
            let mut tmp = [0u8; 2048];
            let got = unsafe {
                (ctx.api.buffer_extract)(buf, 0, tmp.as_mut_ptr().cast(), size)
            };
            if got == size && tmp[0] >> 6 == 2 {
                let seq = u16::from_be_bytes([tmp[2], tmp[3]]);
                ctx.retransmit.insert(seq, &tmp[..got]);
            }
        }
    }
}

unsafe extern "C" fn destroy_retransmit_probe_ctx(user_data: *mut c_void) {
    if !user_data.is_null() {
        drop(unsafe { Box::from_raw(user_data as *mut RetransmitProbeCtx) });
    }
}

unsafe fn attach_retransmit_probe(
    api: &'static GstApi,
    pipeline: *mut c_void,
    retransmit: Arc<RtpRetransmit>,
) {
    let elem = unsafe { (api.bin_get_by_name)(pipeline, c"sl_udpsink".as_ptr()) };
    if elem.is_null() {
        return;
    }
    let pad = unsafe { (api.element_get_static_pad)(elem, c"sink".as_ptr()) };
    unsafe { (api.object_unref)(elem) };
    if pad.is_null() {
        return;
    }
    for (kind, callback) in [
        (GST_PAD_PROBE_TYPE_BUFFER, on_retransmit_buffer as GstPadProbeCb),
        (GST_PAD_PROBE_TYPE_BUFFER_LIST, on_retransmit_list as GstPadProbeCb),
    ] {
        let ctx = Box::new(RetransmitProbeCtx { api, retransmit: Arc::clone(&retransmit) });
        unsafe {
            (api.pad_add_probe)(
                pad, kind, callback, Box::into_raw(ctx).cast(), Some(destroy_retransmit_probe_ctx),
            );
        }
    }
    unsafe { (api.object_unref)(pad) };
}

unsafe fn attach_probe(
    api: &GstApi,
    pipeline: *mut c_void,
    elem_name: &CStr,
    pad_name: &CStr,
    stage: ProbeStage,
    tracker: &Arc<PerfTracker>,
) {
    let elem = unsafe { (api.bin_get_by_name)(pipeline, elem_name.as_ptr()) };
    if elem.is_null() {
        return;
    }
    let pad = unsafe { (api.element_get_static_pad)(elem, pad_name.as_ptr()) };
    unsafe { (api.object_unref)(elem) };
    if pad.is_null() {
        return;
    }
    let ctx = Box::into_raw(Box::new(ProbeCtx {
        tracker: tracker.clone(),
        stage,
    }));
    unsafe {
        (api.pad_add_probe)(
            pad,
            GST_PAD_PROBE_TYPE_BUFFER,
            on_pad_buffer,
            ctx.cast(),
            Some(destroy_probe_ctx),
        );
        (api.object_unref)(pad);
    }
}

pub struct InProcessPipeline {
    api: &'static GstApi,
    pipeline: *mut c_void,
    enc_elem: *mut c_void,
    bus: *mut c_void,
    stop_flag: Arc<AtomicBool>,
    forced_keyframes: Arc<AtomicU32>,
    rate_limited: Arc<AtomicBool>,
    frames_seen: Arc<std::sync::atomic::AtomicU64>,
    real_frames: Arc<std::sync::atomic::AtomicU64>,
    bus_thread: Option<std::thread::JoinHandle<()>>,
    exit_rx: Option<tokio::sync::oneshot::Receiver<Result<()>>>,
}

// Raw GStreamer element/bus pointers are thread-safe to ref/send/stop under GStreamer's API guarantees.
unsafe impl Send for InProcessPipeline {}

impl InProcessPipeline {
    /// True when the current config can run directly inside `slatelink-host` via GStreamer FFI.
    /// Hybrid Intel/NVIDIA laptops where `LIBVA_DRIVER_NAME=nvidia` must be stripped/overridden for
    /// `vapostproc` stay on the subprocess launcher so process env stays untouched.
    pub fn is_supported(cfg: &CaptureConfig) -> bool {
        let needs_vaapi_env_fix = std::env::var("LIBVA_DRIVER_NAME").as_deref() == Ok("nvidia")
            && (cfg.encoder == EncoderBackend::Vaapi
                || (cfg.encoder == EncoderBackend::Nvenc
                    && cfg.compositor_gpu != crate::capture::GpuVendor::Nvidia));
        !needs_vaapi_env_fix
    }

    pub fn launch(gst_args: &[String]) -> Result<Self> {
        Self::launch_with_retransmit(gst_args, None)
    }

    pub fn launch_with_retransmit(
        gst_args: &[String],
        retransmit: Option<Arc<RtpRetransmit>>,
    ) -> Result<Self> {
        let api = load_gst_api()?;
        let args = if gst_args.first().map(String::as_str) == Some("-e") {
            &gst_args[1..]
        } else {
            gst_args
        };
        let c_args: Vec<CString> = args
            .iter()
            .map(|a| CString::new(a.as_str()).context("NUL byte in GStreamer argument"))
            .collect::<Result<_>>()?;
        let mut ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());

        let mut err: *mut GError = std::ptr::null_mut();
        let pipeline = unsafe { (api.parse_launchv)(ptrs.as_mut_ptr(), &mut err) };
        if pipeline.is_null() {
            let msg = unsafe { take_gerror(api, err, "gst_parse_launchv returned NULL") };
            anyhow::bail!("{msg}");
        }
        if !err.is_null() {
            let msg = unsafe { take_gerror(api, err, "partial GStreamer parse error") };
            unsafe { (api.object_unref)(pipeline) };
            anyhow::bail!("{msg}");
        }

        let bus = unsafe { (api.pipeline_get_bus)(pipeline) };
        let enc_elem = unsafe { (api.bin_get_by_name)(pipeline, c"sl_enc".as_ptr()) };

        let forced_keyframes = Arc::new(AtomicU32::new(0));
        let frames_seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let real_frames = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let rate_limited = Arc::new(AtomicBool::new(false));
        let tracker = Arc::new(PerfTracker {
            rate_limited: rate_limited.clone(),
            frames_seen: frames_seen.clone(),
            real_frames: real_frames.clone(),
            last_mem: std::sync::atomic::AtomicUsize::new(0),
            api,
            inner: Mutex::new(PerfWindow::new()),
            forced_keyframes: forced_keyframes.clone(),
        });
        unsafe {
            attach_probe(api, pipeline, c"sl_src", c"src", ProbeStage::SrcOut, &tracker);
            attach_probe(api, pipeline, c"sl_queue", c"src", ProbeStage::QueueOut, &tracker);
            attach_probe(api, pipeline, c"sl_enc", c"sink", ProbeStage::EncIn, &tracker);
            attach_probe(api, pipeline, c"sl_enc", c"src", ProbeStage::EncOut, &tracker);
            if let Some(rt) = retransmit {
                attach_retransmit_probe(api, pipeline, rt);
            }
        }

        let ret = unsafe { (api.element_set_state)(pipeline, GST_STATE_PLAYING) };
        if ret == GST_STATE_CHANGE_FAILURE {
            let err_msg = unsafe { poll_bus_error(api, bus) }
                .unwrap_or_else(|| "GStreamer pipeline failed to enter PLAYING state".into());
            unsafe {
                (api.element_set_state)(pipeline, GST_STATE_NULL);
                if !enc_elem.is_null() {
                    (api.object_unref)(enc_elem);
                }
                if !bus.is_null() {
                    (api.object_unref)(bus);
                }
                (api.object_unref)(pipeline);
            }
            anyhow::bail!("{err_msg}");
        }

        // Wait briefly for preroll/open errors so broken codecs fail cleanly right here.
        unsafe { (api.element_get_state)(pipeline, std::ptr::null_mut(), std::ptr::null_mut(), 500_000_000) };
        if let Some(err_msg) = unsafe { poll_bus_error(api, bus) } {
            unsafe {
                (api.element_set_state)(pipeline, GST_STATE_NULL);
                if !enc_elem.is_null() {
                    (api.object_unref)(enc_elem);
                }
                if !bus.is_null() {
                    (api.object_unref)(bus);
                }
                (api.object_unref)(pipeline);
            }
            anyhow::bail!("{err_msg}");
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel();
        let bus_ptr = bus as usize;
        let flag = stop_flag.clone();
        let bus_thread = std::thread::Builder::new()
            .name("slatelink-gst-bus".into())
            .spawn(move || {
                let bus = bus_ptr as *mut c_void;
                let res = loop {
                    if flag.load(Ordering::Acquire) {
                        break Ok(());
                    }
                    // One pop for both types: a filtered pop discards every message outside its
                    // mask, so popping ERROR alone would silently drop the EOS.
                    let msg = unsafe {
                        (api.bus_timed_pop_filtered)(bus, 50_000_000, GST_MESSAGE_ERROR | GST_MESSAGE_EOS)
                    };
                    if msg.is_null() {
                        continue;
                    }
                    let kind = unsafe { (*(msg as *const GstMessageHead)).msg_type };
                    if kind == GST_MESSAGE_ERROR {
                        let text = unsafe { extract_bus_error(api, msg) };
                        break Err(anyhow::anyhow!("{text}"));
                    }
                    unsafe { (api.mini_object_unref)(msg) };
                    // EOS: the source ended (PipeWire stream gone). Report it as an error so
                    // the capture loop restarts the stream instead of treating it as a clean stop.
                    break Err(anyhow::anyhow!("GStreamer video pipeline reached end-of-stream"));
                };
                let _ = exit_tx.send(res);
            })
            .ok();

        Ok(Self {
            api,
            pipeline,
            enc_elem,
            bus,
            stop_flag,
            forced_keyframes,
            rate_limited,
            frames_seen,
            real_frames,
            bus_thread,
            exit_rx: Some(exit_rx),
        })
    }

    /// Frames the capture source has produced so far (the stall watchdog compares these).
    pub fn frames_seen(&self) -> u64 {
        self.frames_seen.load(Ordering::Relaxed)
    }

    /// Frames with new content (keepalive repeats excluded).
    pub fn real_frames(&self) -> u64 {
        self.real_frames.load(Ordering::Relaxed)
    }

    pub fn take_exit_rx(&mut self) -> Option<tokio::sync::oneshot::Receiver<Result<()>>> {
        self.exit_rx.take()
    }

    pub fn limit_frame_rate(&self, enabled: bool) {
        self.rate_limited.store(enabled, Ordering::Relaxed);
    }

    pub fn set_bitrate(&self, kbps: u32) {
        if !self.enc_elem.is_null() {
            if let Ok(value) = CString::new(kbps.to_string()) {
                unsafe { (self.api.util_set_object_arg)(self.enc_elem, c"bitrate".as_ptr(), value.as_ptr()) };
            }
        }
    }

    /// Ask the active encoder (`nvh265enc` / `vah265enc` / `x265enc`) for an immediate IDR frame
    /// with full headers (`all_headers=TRUE`) without restarting the pipeline.
    pub fn request_keyframe(&self) {
        let target = if !self.enc_elem.is_null() {
            self.enc_elem
        } else {
            self.pipeline
        };
        if target.is_null() {
            return;
        }
        let count = self.forced_keyframes.fetch_add(1, Ordering::Relaxed) + 1;
        unsafe {
            let ev = (self.api.video_event_new_upstream_force_key_unit)(GST_CLOCK_TIME_NONE, 1, count);
            if !ev.is_null() {
                let ok = (self.api.element_send_event)(target, ev);
                debug!(count, accepted = ok != 0, "Pushed upstream force-key-unit event");
            }
        }
    }

    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if !self.pipeline.is_null() {
            unsafe { (self.api.element_set_state)(self.pipeline, GST_STATE_NULL) };
        }
        if let Some(handle) = self.bus_thread.take() {
            let _ = handle.join();
        }
        if !self.enc_elem.is_null() {
            unsafe { (self.api.object_unref)(self.enc_elem) };
            self.enc_elem = std::ptr::null_mut();
        }
        if !self.bus.is_null() {
            unsafe { (self.api.object_unref)(self.bus) };
            self.bus = std::ptr::null_mut();
        }
        if !self.pipeline.is_null() {
            unsafe { (self.api.object_unref)(self.pipeline) };
            self.pipeline = std::ptr::null_mut();
        }
    }
}

impl Drop for InProcessPipeline {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

unsafe fn extract_bus_error(api: &GstApi, msg: *mut c_void) -> String {
    let mut err: *mut GError = std::ptr::null_mut();
    let mut dbg: *mut c_char = std::ptr::null_mut();
    unsafe { (api.message_parse_error)(msg, &mut err, &mut dbg) };
    let text = unsafe { take_gerror(api, err, "GStreamer pipeline error") };
    if !dbg.is_null() {
        unsafe { (api.g_free)(dbg.cast()) };
    }
    unsafe { (api.mini_object_unref)(msg) };
    text
}

unsafe fn poll_bus_error(api: &GstApi, bus: *mut c_void) -> Option<String> {
    if bus.is_null() {
        return None;
    }
    // ERROR and EOS in one pop: a filtered pop discards every message outside its mask, so an
    // EOS during start-up would otherwise be lost and the dead pipeline look alive.
    let msg = unsafe { (api.bus_pop_filtered)(bus, GST_MESSAGE_ERROR | GST_MESSAGE_EOS) };
    if msg.is_null() {
        return None;
    }
    if unsafe { (*(msg as *const GstMessageHead)).msg_type } == GST_MESSAGE_ERROR {
        return Some(unsafe { extract_bus_error(api, msg) });
    }
    unsafe { (api.mini_object_unref)(msg) };
    Some("GStreamer video pipeline reached end-of-stream while starting".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_process_gstreamer_loads_and_forces_keyframe_when_available() {
        let Ok(api) = load_gst_api() else {
            return; // headless test env without libgstreamer
        };
        let args = vec![
            "-e".into(),
            "videotestsrc".into(),
            "num-buffers=30".into(),
            "name=sl_src".into(),
            "!".into(),
            "video/x-raw,width=160,height=120,framerate=30/1".into(),
            "!".into(),
            "queue".into(),
            "name=sl_queue".into(),
            "!".into(),
            "fakesink".into(),
            "name=sl_enc".into(),
            "sync=false".into(),
        ];
        let _ = api;
        let Ok(mut pipe) = InProcessPipeline::launch(&args) else {
            return;
        };
        pipe.request_keyframe();
        assert_eq!(pipe.forced_keyframes.load(Ordering::Relaxed), 1);
        let _ = pipe.take_exit_rx();
        pipe.stop();
    }

    #[test]
    fn in_process_gstreamer_returns_error_cleanly_on_invalid_pipeline() {
        let Ok(_) = load_gst_api() else {
            return;
        };
        let args = vec!["videotestsrc".into(), "!".into(), "nonexistent_slatelink_enc".into()];
        assert!(InProcessPipeline::launch(&args).is_err());
    }

    #[test]
    fn outgoing_rtp_packets_are_cached_for_retransmission() {
        let Ok(_) = load_gst_api() else {
            return; // headless test env without libgstreamer
        };
        let gst_recv = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        gst_recv.set_read_timeout(Some(Duration::from_millis(1500))).unwrap();
        let gst_addr = gst_recv.local_addr().unwrap();
        let tablet_recv = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        tablet_recv.set_read_timeout(Some(Duration::from_millis(1500))).unwrap();
        let tablet_addr = tablet_recv.local_addr().unwrap();
        let cache = Arc::new(RtpRetransmit::new(tablet_addr).unwrap());

        let args = vec![
            "videotestsrc".into(),
            "num-buffers=120".into(),
            "name=sl_src".into(),
            "!".into(),
            "video/x-raw,width=64,height=64,framerate=60/1".into(),
            "!".into(),
            "rtpvrawpay".into(),
            "mtu=1400".into(),
            "!".into(),
            "udpsink".into(),
            "name=sl_udpsink".into(),
            "host=127.0.0.1".into(),
            format!("port={}", gst_addr.port()),
            "sync=false".into(),
            "async=false".into(),
        ];
        let Ok(pipe) = InProcessPipeline::launch_with_retransmit(&args, Some(cache.clone())) else {
            return;
        };
        let mut buf = [0u8; 2048];
        let (n, _) = gst_recv.recv_from(&mut buf).expect("pipeline sends an RTP packet");
        assert!(n >= 12);
        assert_eq!((buf[0] >> 6) & 3, 2, "RTP version 2");
        let original = buf[..n].to_vec();
        let seq = u16::from_be_bytes([original[2], original[3]]);

        cache.retransmit(seq, 1);
        let (m, _) = tablet_recv.recv_from(&mut buf).expect("retransmitted packet");
        assert_eq!(m, original.len());
        assert_eq!(&buf[..m], &original[..]);
        // UDP delivery can wake the receiver before the worker accounts for the send.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while cache.stats().1 == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(cache.stats(), (1, 1, 0));
        pipe.stop();
    }

    #[test]
    #[ignore = "requires GStreamer x265enc and rtph265pay"]
    fn fragmented_hevc_packets_can_be_recovered() {
        use std::net::UdpSocket;
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let replay = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        replay.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let cache = Arc::new(RtpRetransmit::new(replay.local_addr().unwrap()).unwrap());
        let args = format!(
            "videotestsrc num-buffers=1 pattern=snow ! video/x-raw,width=320,height=240 \
             ! x265enc tune=zerolatency speed-preset=ultrafast ! rtph265pay mtu=1400 \
             ! udpsink name=sl_udpsink host=127.0.0.1 port={} sync=false async=false",
            rx.local_addr().unwrap().port()
        ).split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        let pipe = InProcessPipeline::launch_with_retransmit(&args, Some(cache.clone())).unwrap();
        let mut packet = [0; 2048];
        let mut count = 0;
        loop {
            let n = rx.recv(&mut packet).unwrap();
            if (packet[12] >> 1) & 63 == 49 {
                let seq = u16::from_be_bytes([packet[2], packet[3]]);
                cache.retransmit(seq, 1);
                let mut copy = [0; 2048];
                let len = replay.recv(&mut copy).expect("HEVC fragment missing from cache");
                assert_eq!(&copy[..len], &packet[..n]);
                count += 1;
            }
            if packet[1] & 128 != 0 { break; }
        }
        assert!(count > 1);
        pipe.stop();
    }
}
