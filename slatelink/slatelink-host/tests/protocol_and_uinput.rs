use bytes::BytesMut;
use slatelink_host::capture::{
    gpu_from_drivers, Desktop,
    build_gst_args, resolve_encoder, CaptureConfig, EncoderBackend, GpuVendor, MonitorPosition,
    PipeWireTarget,
};
use slatelink_host::protocol::*;
use slatelink_host::transport::drain_pen_packets;
use slatelink_host::uinput_pen::StylusCalibration;

fn sample_packet(sequence: u32) -> PenPacket {
    PenPacket {
        version: PROTOCOL_VERSION,
        flags: PenFlags {
            in_range: true,
            tip_contact: true,
            barrel_primary: true,
            barrel_secondary: false,
            eraser_active: false,
            hover_only: false,
        },
        distance: 0,
        sequence,
        timestamp_us: 9_841_200,
        x: 32_768,
        y: 49_152,
        pressure: 3_412,
        tilt_x: -38,
        tilt_y: 24,
        twist: 215,
    }
}

#[test]
fn round_trip_24_byte_pen_packet_preserves_all_axes() {
    let pkt = sample_packet(42_198);
    let encoded = pkt.encode();
    assert_eq!(encoded.len(), PACKET_SIZE);
    let decoded = PenPacket::decode(&encoded).expect("valid packet should decode");
    assert_eq!(decoded, pkt);
}

#[test]
fn rejects_corrupted_crc_payload() {
    let mut wire = sample_packet(7).encode();
    wire[16] ^= 0xFF;
    assert!(matches!(
        PenPacket::decode(&wire),
        Err(DecodeError::CrcMismatch { .. })
    ));
}

#[test]
fn sequence_guard_drops_stale_udp_packets_and_resyncs_on_client_restart() {
    let mut guard = SequenceGuard::default();
    assert!(guard.accept(100));
    assert!(guard.accept(101));
    assert!(!guard.accept(101)); // duplicate
    assert!(!guard.accept(99));  // out-of-order
    assert!(guard.accept(104));  // gap of 2
    assert_eq!(guard.dropped_out_of_order, 2);
    assert_eq!(guard.gaps_detected, 2);

    // Client restarted from sequence 1 after previous high sequence 104
    assert!(guard.accept(1));
    assert_eq!(guard.resyncs, 1);
    assert!(guard.accept(2));
}

#[test]
fn pressure_curves_preserve_endpoints_and_monotonicity() {
    for preset in [
        PressurePreset::Linear,
        PressurePreset::Soft,
        PressurePreset::Firm,
        PressurePreset::SCurve,
        PressurePreset::Custom,
    ] {
        assert_eq!(apply_pressure_curve(0, preset, 1.3), 0);
        assert_eq!(
            apply_pressure_curve(MAX_WACOM_PRESSURE, preset, 1.3),
            MAX_WACOM_PRESSURE
        );
        let low = apply_pressure_curve(1024, preset, 1.3);
        let mid = apply_pressure_curve(2048, preset, 1.3);
        let high = apply_pressure_curve(3072, preset, 1.3);
        assert!(low <= mid && mid <= high);
    }
}

#[test]
fn tcp_stream_framing_handles_partial_splits_and_garbage_resync() {
    let p1 = sample_packet(1);
    let p2 = sample_packet(2);
    let w1 = p1.encode();
    let w2 = p2.encode();

    let mut buf = BytesMut::new();
    // Leading noise + partial first packet (split at 11 bytes)
    buf.extend_from_slice(&[0x00, 0xFF, 0x12, 0x53, 0x00]);
    buf.extend_from_slice(&w1[..11]);
    assert!(drain_pen_packets(&mut buf).is_empty());

    // Remainder of p1 + fake "SL" noise + full p2
    buf.extend_from_slice(&w1[11..]);
    let mut parsed = drain_pen_packets(&mut buf);
    assert_eq!(parsed, vec![p1]);

    buf.extend_from_slice(&[0x53, 0x4C, 0x99]); // false magic
    buf.extend_from_slice(&w2);
    parsed = drain_pen_packets(&mut buf);
    assert_eq!(parsed, vec![p2]);
    assert!(buf.is_empty());
}

#[test]
fn calibration_maps_and_clamps_tilt() {
    let cal = StylusCalibration {
        tilt_scale: 1.5,
        invert_tilt_x: true,
        invert_tilt_y: false,
        ..Default::default()
    };
    assert_eq!(cal.map_tilt(-40, 80), (60, 90));
}

#[test]
fn gstreamer_pipeline_builder_targets_portal_fd_and_expected_encoder() {
    let cfg = CaptureConfig {
        width: 2560,
        height: 1600,
        refresh_hz: 120,
        bitrate_kbps: 32000,
        video_port: 7420,
        target_host: "192.168.1.50".into(),
        transport_usb: true,
        encoder: EncoderBackend::Vaapi,
        compositor_gpu: GpuVendor::Intel,
        hyprland_output: "SLATELINK-1".into(),
        create_headless: true,
        monitor_position: MonitorPosition::Right,
        monitor_scale: 1.0,
        mirror_of: None,
        tablet_output: Some("SLATELINK-1".into()),
        aspect_borders: true,
        pen_only: false,
        node_id_override: None,
        reset_portal_token: false,
        desktop: Desktop::Hyprland, gpu_zero_copy: false, game_mode: false,
    };
    let args = build_gst_args(
        &cfg,
        &PipeWireTarget {
            fd: Some(3),
            node_id: 77,
            pipewire_serial: Some(9001),
        },
    );
    let joined = args.join(" ");
    assert!(joined.contains("fd=3 target-object=9001"));
    assert!(joined.contains("vapostproc"));
    assert!(joined.contains("vah265enc aud=true"));
    assert!(joined.contains("tcpserversink host=127.0.0.1 port=7420"));

    let wifi_cfg = CaptureConfig {
        transport_usb: false,
        encoder: EncoderBackend::Nvenc,
        ..cfg
    };
    let wifi_args = build_gst_args(
        &wifi_cfg,
        &PipeWireTarget {
            fd: None,
            node_id: 42,
            pipewire_serial: None,
        },
    )
    .join(" ");
    assert!(wifi_args.contains("path=42"));
    assert!(wifi_args.contains("nvh265enc aud=true"));
    assert!(wifi_args.contains("rtph265pay config-interval=1 mtu=1400"));
    assert!(wifi_args.contains("vbv-buffer-size=800")); // 3 frames of 32 Mbit/s at 120 fps on Wi-Fi
    assert!(wifi_args.contains("udpsink name=sl_udpsink host=192.168.1.50 port=7420 sync=false async=false buffer-size=65536 qos-dscp=34"));
}

#[test]
fn pipeline_locks_frame_rate_and_keeps_static_screens_flowing() {
    let cfg = CaptureConfig {
        width: 2560,
        height: 1600,
        refresh_hz: 90,
        bitrate_kbps: 40000,
        video_port: 7420,
        target_host: "127.0.0.1".into(),
        transport_usb: true,
        encoder: EncoderBackend::Vaapi,
        compositor_gpu: GpuVendor::Intel,
        hyprland_output: "SLATELINK-1".into(),
        create_headless: true,
        monitor_position: MonitorPosition::Right,
        monitor_scale: 1.0,
        mirror_of: None,
        tablet_output: None,
        aspect_borders: false,
        pen_only: false,
        node_id_override: None,
        reset_portal_token: false,
        desktop: Desktop::Hyprland, gpu_zero_copy: false, game_mode: false,
    };
    let joined = build_gst_args(
        &cfg,
        &PipeWireTarget { fd: Some(3), node_id: 1, pipewire_serial: None },
    )
    .join(" ");
    assert!(joined.contains("keepalive-time=17")); // 1.5 frame intervals: never races a real frame
    assert!(joined.contains("videorate drop-only=true max-rate=99 ! capssetter join=true replace=false caps=video/x-raw,framerate=90/1"));
    assert!(joined.contains("rtph265pay config-interval=-1 mtu=60000 ! rtpstreampay ! tcpserversink"));
    assert!(joined.contains("leaky=downstream"));
    assert!(joined.contains("key-int-max=90")); // child process: no keyframe requests, 1 s GOP
    assert!(joined.contains("target-usage=7"));
    let inproc = slatelink_host::capture::build_gst_args_for(
        &cfg,
        &PipeWireTarget { fd: Some(3), node_id: 1, pipewire_serial: None },
        true,
    )
    .join(" ");
    assert!(inproc.contains("key-int-max=180")); // in-process: IDR on request, 2 s safety net
}

#[test]
fn pen_button_key_combos_parse_with_modifiers_first() {
    use evdev::Key;
    use slatelink_host::uinput_pen::parse_key_combo;
    assert_eq!(parse_key_combo("e").unwrap(), vec![Key::KEY_E]);
    assert_eq!(
        parse_key_combo("z+Ctrl").unwrap(),
        vec![Key::KEY_LEFTCTRL, Key::KEY_Z]
    );
    assert_eq!(
        parse_key_combo("shift+F5").unwrap(),
        vec![Key::KEY_LEFTSHIFT, Key::KEY_F5]
    );
    assert!(parse_key_combo("").unwrap().is_empty());
    assert!(parse_key_combo("ctrl+nosuchkey").is_err());
}

#[test]
fn nvenc_paths_match_the_compositor_gpu() {
    assert_eq!(resolve_encoder(EncoderBackend::Auto, GpuVendor::Intel), EncoderBackend::Vaapi);
    assert_eq!(resolve_encoder(EncoderBackend::Auto, GpuVendor::Nvidia), EncoderBackend::Nvenc);
    assert_eq!(resolve_encoder(EncoderBackend::Nvenc, GpuVendor::Intel), EncoderBackend::Nvenc);

    let base = CaptureConfig {
        width: 2560,
        height: 1600,
        refresh_hz: 120,
        bitrate_kbps: 40000,
        video_port: 7420,
        target_host: "127.0.0.1".into(),
        transport_usb: true,
        encoder: EncoderBackend::Nvenc,
        compositor_gpu: GpuVendor::Intel,
        hyprland_output: "SLATELINK-1".into(),
        create_headless: true,
        monitor_position: MonitorPosition::Right,
        monitor_scale: 1.0,
        mirror_of: None,
        tablet_output: None,
        aspect_borders: true,
        pen_only: false,
        node_id_override: None,
        reset_portal_token: false,
        desktop: Desktop::Hyprland, gpu_zero_copy: false, game_mode: false,
    };
    let target = PipeWireTarget { fd: Some(3), node_id: 1, pipewire_serial: None };

    let hybrid = build_gst_args(&base, &target).join(" ");
    assert!(hybrid.contains("vapostproc add-borders=true ! video/x-raw,format=NV12,width=2560,height=1600,colorimetry=bt709 ! cudaupload ! nvh265enc"));
    assert!(!hybrid.contains("vah265enc"));

    let nv_desktop = CaptureConfig { compositor_gpu: GpuVendor::Nvidia, ..base };
    let nv = build_gst_args(&nv_desktop, &target).join(" ");
    assert!(nv.contains("videoconvertscale add-borders=true"));
    assert!(nv.contains("cudaupload ! nvh265enc"));
    assert!(!nv.contains("vapostproc"));
}

#[test]
fn touch_key_mouse_messages_round_trip_and_mix_with_pen_frames() {
    use slatelink_host::transport::drain_input_messages;
    let touch = InputMessage::Touch(TouchPacket {
        sequence: 7, slot: 3, contact: true, frame_end: true, cancel_all: false,
        touchpad: true,
        x: 1234, y: 65000, major: 40,
    });
    let key = InputMessage::Key(KeyPacket { sequence: 8, state: KEY_STATE_DOWN, code: 30 });
    let mouse = InputMessage::Mouse(MousePacket {
        sequence: 9, buttons: MOUSE_BTN_LEFT | MOUSE_BTN_BACK, dx: -15, dy: 300, wheel_v: -120, wheel_h: 60,
    });
    let req = InputMessage::KeyframeReq { sequence: 10 };
    let nack = InputMessage::Nack { sequence: 11, base_seq: 65_530, bits: 0x8000_0000_0000_0005 };
    let audio_nack = InputMessage::AudioNack { sequence: 12, base_seq: 42, bits: 0x2A };
    assert_eq!(InputMessage::decode(&nack.encode()).unwrap(), nack);
    assert_eq!(InputMessage::decode(&audio_nack.encode()).unwrap(), audio_nack);
    assert_eq!(InputMessage::decode(&req.encode()).unwrap(), req);
    for m in [touch, key, mouse] {
        assert_eq!(InputMessage::decode(&m.encode()).unwrap(), m);
    }
    let mut corrupted = key.encode();
    corrupted[9] ^= 0xFF;
    assert!(InputMessage::decode(&corrupted).is_err());

    // Interleaved stream with garbage and a split tail.
    let mut stream = Vec::new();
    stream.extend_from_slice(&sample_packet(1).encode());
    stream.extend_from_slice(b"\x00\x53\x99junk");
    stream.extend_from_slice(&touch.encode());
    stream.extend_from_slice(&key.encode());
    stream.extend_from_slice(&mouse.encode()[..10]);
    let mut buf = BytesMut::from(&stream[..]);
    let got = drain_input_messages(&mut buf);
    assert_eq!(got.len(), 3);
    assert!(matches!(got[0], InputMessage::Pen(_)));
    assert_eq!(got[1], touch);
    assert_eq!(got[2], key);
    buf.extend_from_slice(&mouse.encode()[10..]);
    assert_eq!(drain_input_messages(&mut buf), vec![mouse]);
}

#[test]
fn hyprland_monitor_json_maps_to_logical_layout() {
    use slatelink_host::hypr_ipc::{parse_monitors_json, HyprState};
    let json = r#"[
      {"name":"eDP-1","x":352,"y":0,"width":3072,"height":1920,"scale":1.3333334,"transform":0,"disabled":false},
      {"name":"SLATELINK-1","x":2656,"y":0,"width":2560,"height":1600,"scale":1.0,"transform":0,"disabled":false},
      {"name":"OFF","x":0,"y":0,"width":100,"height":100,"scale":1.0,"transform":0,"disabled":true}
    ]"#;
    let monitors = parse_monitors_json(json);
    assert_eq!(monitors.len(), 2);
    assert_eq!((monitors[0].w, monitors[0].h), (2304.0, 1440.0));
    let state = HyprState { active_class: String::new(), monitors };
    assert_eq!(state.layout_box(), Some((352.0, 0.0, 4864.0, 1600.0)));
    assert_eq!(state.target_rect(Some("SLATELINK-1")), Some((2656.0, 0.0, 2560.0, 1600.0)));
    assert_eq!(state.target_rect(Some("all")), state.layout_box());
}

#[test]
fn audio_pipeline_uses_low_latency_raw_pcm_per_transport() {
    use slatelink_host::audio::{build_audio_args, AudioConfig};
    let usb = build_audio_args(&AudioConfig { port: 7422, transport_usb: true, target_host: "x".into(), relay_port: None, game_mode: false }).join(" ");
    assert!(usb.contains("pulsesrc device=@DEFAULT_MONITOR@"));
    assert!(usb.contains("latency-time=4000 buffer-time=60000 !"), "{usb}");
    assert!(usb.contains("buffers-max=25"));
    let game = build_audio_args(&AudioConfig { port: 7422, transport_usb: true, target_host: "x".into(), relay_port: None, game_mode: true }).join(" ");
    assert!(game.contains("buffer-time=40000 !") && game.contains("buffers-max=8"), "{game}");
    assert!(usb.contains("audio/x-raw,format=S16LE,rate=48000,channels=2"));
    assert!(usb.contains("tcpserversink host=127.0.0.1 port=7422"));
    let wifi = build_audio_args(&AudioConfig { port: 7422, transport_usb: false, target_host: "192.168.100.15".into(), relay_port: None, game_mode: false }).join(" ");
    assert!(wifi.contains("audio/x-raw,format=S16BE,rate=48000,channels=2") && !wifi.contains("audioconvert"), "{wifi}");
    assert!(wifi.contains("min-ptime=4000000 max-ptime=4000000"));
    assert!(wifi.contains("udpsink host=192.168.100.15 port=7422"));
    let relayed = build_audio_args(&AudioConfig { port: 7422, transport_usb: false, target_host: "192.168.100.15".into(), relay_port: Some(5555), game_mode: false }).join(" ");
    assert!(relayed.contains("udpsink host=127.0.0.1 port=5555"), "{relayed}");
}

#[test]
fn detects_user_monitor_rules_but_not_comments_or_keybind_strings() {
    use slatelink_host::capture::config_has_monitor_rule;
    let hyprmod = "-- Monitors\nhl.monitor({\n    output = \"SLATELINK-1\",\n    mode = \"1920x1080@60.00Hz\",\n})\n";
    assert!(config_has_monitor_rule(hyprmod, "SLATELINK-1"));
    assert!(!config_has_monitor_rule(hyprmod, "eDP-1"));
    let one_line = "hl.monitor({ output = 'SLATELINK-1', mode = \"preferred\" })";
    assert!(config_has_monitor_rule(one_line, "SLATELINK-1"));
    let commented = "-- hl.monitor({ output = \"SLATELINK-1\", mode = \"2560x1600@90\" })\n";
    assert!(!config_has_monitor_rule(commented, "SLATELINK-1"));
    let keybind = "hl.bind(\"SUPER + ALT + T\", hl.dsp.exec_cmd(\"hyprctl eval 'hl.monitor({ output = \\\"SLATELINK-1\\\", mode = \\\"2560x1600@90\\\" })'\"))\n";
    assert!(!config_has_monitor_rule(keybind, "SLATELINK-1"));
    let device_rule = "hl.device({ name = \"slatelink-s-pen-digitizer\", output = \"SLATELINK-1\" })\n";
    assert!(!config_has_monitor_rule(device_rule, "SLATELINK-1"));
    assert!(config_has_monitor_rule("monitor = SLATELINK-1, 2560x1600@120, auto, 1\n", "SLATELINK-1"));
    assert!(!config_has_monitor_rule("# monitor = SLATELINK-1, 2560x1600@120, auto, 1\n", "SLATELINK-1"));
}

#[test]
fn parses_virtual_output_mode_with_rotation() {
    use slatelink_host::capture::parse_output_mode;
    let json = r#"[{"name":"eDP-1","width":3072,"height":1920,"refreshRate":165.0,"transform":0},
                   {"name":"SLATELINK-1","width":1920,"height":1080,"refreshRate":60.0,"transform":1}]"#;
    assert_eq!(parse_output_mode(json, "SLATELINK-1"), Some((1080, 1920, 60.0)));
    assert_eq!(parse_output_mode(json, "missing"), None);
}

/// Ports and names are duplicated in the Python agent/panel and the Android app; keep them equal.
#[test]
fn shared_constants_match() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let py = std::fs::read_to_string(root.join("slatelink-panel/slatelink_common.py")).unwrap();
    let kt = std::fs::read_to_string(
        root.join("../flutter/android/app/src/main/kotlin/dev/slatelink/s9/SlateLinkConst.kt"),
    )
    .unwrap();
    let value = |text: &str, name: &str, sep: &str| -> String {
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with(&format!("{name} ")) || l.contains(&format!("const val {name} ")))
            .unwrap_or_else(|| panic!("{name} missing"));
        let v = line.split(sep).nth(1).unwrap();
        v.split('#').next().unwrap().split("//").next().unwrap().trim().trim_matches('"').to_string()
    };
    for name in ["VIDEO_PORT", "INPUT_PORT", "AUDIO_PORT", "CONTROL_PORT", "BEACON_PORT", "DIRECT_SSID"] {
        assert_eq!(value(&py, name, "="), value(&kt, name, "="), "{name} differs between Python and Kotlin");
    }
    assert_eq!(value(&py, "VIDEO_PORT", "="), "7420");
    assert_eq!(value(&py, "INPUT_PORT", "="), "7421");
}

#[test]
fn gamepad_state_round_trips_and_matches_the_tablet_layout() {
    let g = GamepadPacket {
        sequence: 0x01020304,
        pad: 2,
        disconnect: false,
        buttons: PAD_A | PAD_START | PAD_DPAD_LEFT,
        lx: -32768,
        ly: 32767,
        rx: 1234,
        ry: -1,
        lt: 255,
        rt: 7,
    };
    let bytes = InputMessage::Gamepad(g).encode();
    // Layout the Android GamepadForwarder writes.
    assert_eq!(&bytes[0..4], &[b'S', b'G', 1, 2]);
    assert_eq!(&bytes[4..8], &[4, 3, 2, 1]);
    assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), (1 << 0) | (1 << 7) | (1 << 13));
    assert_eq!(&bytes[12..14], &(-32768i16).to_le_bytes());
    assert_eq!(&bytes[20..22], &[255, 7]);
    assert_eq!(InputMessage::decode(&bytes).unwrap(), InputMessage::Gamepad(g));

    let gone = GamepadPacket { pad: 3, disconnect: true, ..Default::default() };
    assert_eq!(InputMessage::decode(&InputMessage::Gamepad(gone).encode()).unwrap(), InputMessage::Gamepad(gone));
    assert!(gone.is_neutral());
    assert!(!g.is_neutral());

    let mut bad_index = InputMessage::Gamepad(g).encode();
    bad_index[3] = 5;
    let crc = crc16_ccitt(&bad_index[0..22]);
    bad_index[22..24].copy_from_slice(&crc.to_le_bytes());
    assert!(InputMessage::decode(&bad_index).is_err());
}

/// Needs /dev/uinput: `cargo test --release -- --ignored virtual_gamepad`.
#[test]
#[ignore]
fn virtual_gamepad_appears_as_xbox_pad_and_reports_state() {
    use slatelink_host::uinput_extra::VirtualGamepad;
    let mut pad = VirtualGamepad::create().expect("uinput");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let path = evdev::enumerate()
        .find(|(_, d)| d.input_id().vendor() == 0x045E && d.input_id().product() == 0x0B12)
        .map(|(p, _)| p)
        .expect("virtual pad not found");
    let mut dev = evdev::Device::open(&path).unwrap();
    pad.update(&GamepadPacket { buttons: PAD_A | PAD_DPAD_UP | PAD_SHARE, lx: -20000, rt: 200, ..Default::default() }).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let keys = dev.get_key_state().unwrap();
    assert!(keys.contains(evdev::Key::BTN_SOUTH));
    assert!(keys.contains(evdev::Key::KEY_RECORD));
    let abs = dev.get_abs_state().unwrap();
    assert_eq!(abs[evdev::AbsoluteAxisType::ABS_X.0 as usize].value, -20000);
    assert_eq!(abs[evdev::AbsoluteAxisType::ABS_RZ.0 as usize].value, 200);
    assert_eq!(abs[evdev::AbsoluteAxisType::ABS_HAT0Y.0 as usize].value, -1);
    let _ = dev.fetch_events();
    pad.neutral().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(!dev.get_key_state().unwrap().contains(evdev::Key::BTN_SOUTH));
    println!("virtual pad at {}", path.display());
    let out = std::process::Command::new("udevadm")
        .args(["info", "-q", "property", path.to_str().unwrap()])
        .output()
        .unwrap();
    let props = String::from_utf8_lossy(&out.stdout);
    assert!(props.contains("ID_INPUT_JOYSTICK=1"), "{props}");
    println!("{}", props.lines().filter(|l| l.contains("ID_INPUT") || l.contains("TAGS")).collect::<Vec<_>>().join("\n"));
}

#[test]
fn gnome_extend_asks_the_portal_for_a_tablet_sized_virtual_monitor() {
    let target = PipeWireTarget { fd: Some(3), node_id: 7, pipewire_serial: None };
    let mut cfg = CaptureConfig {
        width: 2560, height: 1600, refresh_hz: 60, bitrate_kbps: 30000, video_port: 7420,
        target_host: "x".into(), transport_usb: true, encoder: EncoderBackend::Nvenc,
        compositor_gpu: GpuVendor::Nvidia, hyprland_output: "SLATELINK-1".into(),
        create_headless: true, monitor_position: MonitorPosition::Auto, monitor_scale: 1.0,
        mirror_of: None, tablet_output: None, aspect_borders: true, pen_only: false,
        node_id_override: None, reset_portal_token: false, desktop: Desktop::Gnome, gpu_zero_copy: false, game_mode: false,
    };
    assert!(cfg.portal_virtual_monitor());
    let args = build_gst_args(&cfg, &target).join(" ");
    assert!(args.contains("! video/x-raw,width=2560,height=1600,max-framerate=60/1 !"), "{args}");
    assert!(args.contains("nvh265enc"));
    cfg.gpu_zero_copy = true;
    let zc = build_gst_args(&cfg, &target).join(" ");
    assert!(
        zc.contains("! video/x-raw(memory:DMABuf),width=2560,height=1600,max-framerate=60/1;video/x-raw,width=2560,height=1600,max-framerate=60/1 !"),
        "{zc}"
    );
    assert!(
        zc.contains("! glupload ! glcolorconvert ! video/x-raw(memory:GLMemory),format=NV12,colorimetry=bt709 ! nvh265enc")
            && !zc.contains("cudaupload"),
        "{zc}"
    );
    cfg.gpu_zero_copy = false;
    cfg.mirror_of = Some("DP-1".into());
    assert!(!cfg.portal_virtual_monitor());
    cfg.mirror_of = None;
    cfg.desktop = Desktop::Hyprland;
    assert!(!cfg.portal_virtual_monitor(), "Hyprland makes its own headless output");

    let d = |v: &[&str]| gpu_from_drivers(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(d(&["nvidia"]), GpuVendor::Nvidia);
    assert_eq!(d(&["i915", "nvidia"]), GpuVendor::Intel);
    assert_eq!(d(&["amdgpu"]), GpuVendor::Other);
}

#[test]
fn encoder_choice_falls_back_to_whatever_works() {
    use slatelink_host::capture::choose_encoder;
    let only = |list: &'static [&'static str]| move |e: &str| list.contains(&e);
    // NVIDIA driver loaded: NVENC, silently.
    assert_eq!(choose_encoder(EncoderBackend::Auto, GpuVendor::Nvidia, only(&["nvh265enc", "x265enc"])), (EncoderBackend::Nvenc, None));
    // Secure Boot without the key: NVIDIA card, no NVENC -> CPU, with a reason for the log.
    let (e, note) = choose_encoder(EncoderBackend::Auto, GpuVendor::Other, only(&["x265enc"]));
    assert_eq!(e, EncoderBackend::Software);
    assert!(note.is_some());
    // Intel laptop: VA-API as before.
    assert_eq!(choose_encoder(EncoderBackend::Auto, GpuVendor::Intel, only(&["vah265enc", "nvh265enc"])), (EncoderBackend::Vaapi, None));
    // Explicitly requested but unusable -> falls back.
    assert_eq!(choose_encoder(EncoderBackend::Nvenc, GpuVendor::Nvidia, only(&["x265enc"])).0, EncoderBackend::Software);
}

#[test]
fn software_pipeline_uses_x265_with_low_latency_settings() {
    let target = PipeWireTarget { fd: Some(3), node_id: 7, pipewire_serial: None };
    let cfg = CaptureConfig {
        width: 1600, height: 1000, refresh_hz: 60, bitrate_kbps: 12000, video_port: 7420,
        target_host: "x".into(), transport_usb: false, encoder: EncoderBackend::Software,
        compositor_gpu: GpuVendor::Other, hyprland_output: "SLATELINK-1".into(),
        create_headless: false, monitor_position: MonitorPosition::Auto, monitor_scale: 1.0,
        mirror_of: None, tablet_output: None, aspect_borders: true, pen_only: false,
        node_id_override: None, reset_portal_token: false, desktop: Desktop::Gnome, gpu_zero_copy: false, game_mode: false,
    };
    let args = build_gst_args(&cfg, &target).join(" ");
    assert!(args.contains("video/x-raw,format=I420,width=1600,height=1000 ! x265enc"), "{args}");
    assert!(args.contains("tune=zerolatency") && args.contains("bframes=0") && args.contains("repeat-headers=1"), "{args}");
    assert!(!args.contains("nvh265enc") && !args.contains("vah265enc") && !args.contains("DMABuf"), "{args}");
}

#[test]
fn quality_tradeoffs_only_in_game_mode() {
    use slatelink_host::capture::*;
    let target = PipeWireTarget { fd: Some(3), node_id: 1, pipewire_serial: None };
    let mut cfg = CaptureConfig {
        width: 2560, height: 1600, refresh_hz: 120, bitrate_kbps: 32000, video_port: 7420,
        target_host: "x".into(), transport_usb: true, encoder: EncoderBackend::Nvenc,
        compositor_gpu: GpuVendor::Nvidia, hyprland_output: "SLATELINK-1".into(),
        create_headless: false, monitor_position: MonitorPosition::Auto, monitor_scale: 1.0,
        mirror_of: Some("Virtual-1".into()), tablet_output: None, aspect_borders: true, pen_only: false,
        node_id_override: Some(1), reset_portal_token: false, desktop: Desktop::Gnome, gpu_zero_copy: true,
        game_mode: false,
    };
    let normal = build_gst_args(&cfg, &target).join(" ");
    assert!(normal.contains("preset=p4 tune=low-latency spatial-aq=true"), "{normal}");
    assert!(normal.contains("vbv-buffer-size=2133"), "{normal}"); // 8 frames of 32 Mbit/s at 120 fps
    assert!(normal.contains("units-soft-max=150000000 units-max=300000000"), "{normal}");
    cfg.game_mode = true;
    let game = build_gst_args(&cfg, &target).join(" ");
    assert!(game.contains("preset=p1 tune=ultra-low-latency") && !game.contains("spatial-aq"), "{game}");
    assert!(game.contains("vbv-buffer-size=800"), "{game}"); // 3 frames
    assert!(game.contains("units-soft-max=40000000 units-max=100000000"), "{game}");

    cfg.encoder = EncoderBackend::Software;
    cfg.gpu_zero_copy = false;
    let sw_game = build_gst_args(&cfg, &target).join(" ");
    assert!(sw_game.contains("slices=4:sao=0:"), "{sw_game}");
    cfg.game_mode = false;
    let sw = build_gst_args(&cfg, &target).join(" ");
    assert!(!sw.contains("slices=") && !sw.contains("sao=0"), "{sw}");
}
