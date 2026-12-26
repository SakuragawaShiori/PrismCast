use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use prismcast_capture::{primary_monitor, BgraToNv12Converter, D3dContext, GpuPatternGenerator, WgcCapturer};
use prismcast_codec::{probe_codecs, D3d11HwDecoder, D3d11HwEncoder};
use prismcast_core::{recommend_for_broadband, CaptureSource, FrameSample, PipelineStats, VideoCodec};
use prismcast_net_probe::probe_network;
use prismcast_render::NativeD3d11Presenter;
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

#[derive(Parser)]
#[command(name = "prismcast", about = "High-res high-FPS Windows screen sharing engine (Phase 1A)")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect GPU, monitor, FFmpeg AMF/d3d11va capabilities, IPv6, and proxy TUN adapters.
    Probe,
    /// Run a headless zero-copy GPU loopback benchmark (capture -> shader -> AMF -> d3d11va).
    Loopback {
        #[arg(long, value_enum, default_value_t = SrcArg::Pattern)]
        source: SrcArg,
        #[arg(long, value_enum, default_value_t = CodecArg::Av1)]
        codec: CodecArg,
        #[arg(long, default_value_t = 2560)]
        width: u32,
        #[arg(long, default_value_t = 1440)]
        height: u32,
        #[arg(long, default_value_t = 120)]
        fps: u32,
        #[arg(long, default_value_t = 30)]
        bitrate: u32,
        #[arg(long, default_value_t = 5)]
        seconds: u64,
    },
    /// Open a native D3D11 Flip SwapChain window showing the live encode+decode loopback output.
    Preview {
        #[arg(long, value_enum, default_value_t = SrcArg::Wgc)]
        source: SrcArg,
        #[arg(long, value_enum, default_value_t = CodecArg::Av1)]
        codec: CodecArg,
        #[arg(long, default_value_t = 2560)]
        width: u32,
        #[arg(long, default_value_t = 1440)]
        height: u32,
        #[arg(long, default_value_t = 120)]
        fps: u32,
        #[arg(long, default_value_t = 30)]
        bitrate: u32,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum SrcArg {
    Wgc,
    Pattern,
}

impl From<SrcArg> for CaptureSource {
    fn from(v: SrcArg) -> Self {
        match v {
            SrcArg::Wgc => CaptureSource::Wgc,
            SrcArg::Pattern => CaptureSource::Pattern,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CodecArg {
    Av1,
    Hevc,
}

impl From<CodecArg> for VideoCodec {
    fn from(v: CodecArg) -> Self {
        match v {
            CodecArg::Av1 => VideoCodec::Av1,
            CodecArg::Hevc => VideoCodec::Hevc,
        }
    }
}

fn main() -> Result<()> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Probe => cmd_probe(),
        Commands::Loopback {
            source,
            codec,
            width,
            height,
            fps,
            bitrate,
            seconds,
        } => cmd_loopback(source.into(), codec.into(), width, height, fps, bitrate, seconds),
        Commands::Preview {
            source,
            codec,
            width,
            height,
            fps,
            bitrate,
        } => cmd_preview(source.into(), codec.into(), width, height, fps, bitrate),
    }
}

fn cmd_probe() -> Result<()> {
    let d3d = D3dContext::new()?;
    let (_, mon) = primary_monitor()?;
    let codecs = probe_codecs();
    let net = probe_network();

    println!("=== PrismCast System Probe ===");
    println!(
        "GPU      : {} (VRAM {} MB, vendor={:#06x}, device={:#06x})",
        d3d.adapter_info.description,
        d3d.adapter_info.dedicated_vram_mb,
        d3d.adapter_info.vendor_id,
        d3d.adapter_info.device_id
    );
    println!("Monitor  : {} ({}x{})", mon.device_name, mon.width, mon.height);
    println!("FFmpeg   : {}", codecs.ffmpeg_version);
    println!(
        "Encoders : av1_amf={} | hevc_amf={} | h264_amf={} | av1_nvenc={} | hevc_nvenc={}",
        codecs.av1_amf_encoder,
        codecs.hevc_amf_encoder,
        codecs.h264_amf_encoder,
        codecs.av1_nvenc_encoder,
        codecs.hevc_nvenc_encoder
    );
    println!(
        "Decoders : av1={} | hevc={}",
        codecs.av1_decoder, codecs.hevc_decoder
    );
    println!("Public IPv6 (non-TUN): {}", net.has_public_ipv6);
    if !net.tun_adapters_detected.is_empty() {
        println!("TUN Proxy Detected   : {}", net.tun_adapters_detected.join(", "));
        println!("{}", net.bypass_rules_snippet.trim_end());
    }
    println!("\nAdapters:");
    for a in &net.adapters {
        println!(
            "  - {} [{}]{} | IPv4={:?} | IPv6={:?}",
            a.name,
            a.description,
            if a.is_virtual_tun { " (TUN)" } else { "" },
            a.ipv4_addrs,
            a.global_ipv6_addrs
        );
    }

    println!("\nRecommended bitrates (43.6 Mbps sustained telecom uplink):");
    for n in [1usize, 2, 4] {
        let r = recommend_for_broadband(43.6, n);
        println!(
            "  - {} viewer(s): {:?} | {} Mbps x {}x{}@{}fps | host total ~{:.1} Mbps",
            n,
            r.topology,
            r.per_stream_mbps,
            r.recommended_resolution.0,
            r.recommended_resolution.1,
            r.recommended_fps,
            r.host_total_uplink_mbps
        );
    }
    Ok(())
}

fn cmd_loopback(
    source: CaptureSource,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_mbps: u32,
    seconds: u64,
) -> Result<()> {
    let d3d = D3dContext::new()?;
    let mut converter = BgraToNv12Converter::new(d3d.clone(), width, height)?;
    let mut encoder = D3d11HwEncoder::new(d3d.clone(), codec, width, height, fps, bitrate_mbps)?;
    let mut decoder = D3d11HwDecoder::new(d3d.clone(), codec)?;

    let mut pattern = if matches!(source, CaptureSource::Pattern) {
        Some(GpuPatternGenerator::new(d3d.clone(), width, height)?)
    } else {
        None
    };
    let mut wgc = if matches!(source, CaptureSource::Wgc) {
        Some(WgcCapturer::new_primary(d3d.clone())?)
    } else {
        None
    };

    let target_interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
    let run_dur = Duration::from_secs(seconds.max(1));
    let mut stats = PipelineStats::new(2048);

    println!(
        "=== PrismCast Loopback Benchmark ===\nGPU: {}\nPipeline: {:?} -> Shader(NV12 {}x{}) -> {} ({} Mbps) -> d3d11va\nDuration: {}s @ target {} fps",
        d3d.adapter_info.description, source, width, height, encoder.encoder_name, bitrate_mbps, seconds, fps
    );

    let start = Instant::now();
    let mut next_tick = start;
    let mut decoded_frames = 0u64;
    let mut wgc_new_frames = 0u64;
    let mut idx = 0u64;

    while start.elapsed() < run_dur {
        let now = Instant::now();
        if now < next_tick {
            let rem = next_tick - now;
            if rem > Duration::from_millis(2) {
                std::thread::sleep(rem - Duration::from_millis(1));
            }
            while Instant::now() < next_tick {
                std::hint::spin_loop();
            }
        }
        next_tick += target_interval;
        if next_tick + target_interval < Instant::now() {
            next_tick = Instant::now();
        }

        let t0 = Instant::now();
        let (src_tex, src_w, src_h) = if let Some(ref mut p) = pattern {
            let tex = p.render_next(start.elapsed().as_secs_f32())?.clone();
            (tex, p.width, p.height)
        } else {
            let w = wgc.as_mut().unwrap();
            let (tex, sw, sh, is_new) = w.grab_latest(Duration::from_millis(16))?;
            if is_new {
                wgc_new_frames += 1;
            }
            (tex, sw, sh)
        };
        let t1 = Instant::now();

        let nv12_tex = converter.convert(&src_tex, src_w, src_h)?.clone();
        let t2 = Instant::now();

        let force_idr = idx == 0;
        let packets = encoder.encode_nv12(&nv12_tex, force_idr)?;
        let t3 = Instant::now();

        let mut encoded_bytes = 0usize;
        let mut is_keyframe = false;
        for pkt in &packets {
            encoded_bytes += pkt.data.len();
            is_keyframe |= pkt.is_keyframe;
            if decoder.decode_packet(pkt)?.is_some() {
                decoded_frames += 1;
            }
        }
        let t4 = Instant::now();

        stats.record(FrameSample {
            capture_ms: (t1 - t0).as_secs_f64() * 1000.0,
            convert_ms: (t2 - t1).as_secs_f64() * 1000.0,
            encode_ms: (t3 - t2).as_secs_f64() * 1000.0,
            decode_ms: (t4 - t3).as_secs_f64() * 1000.0,
            present_ms: 0.0,
            total_ms: (t4 - t0).as_secs_f64() * 1000.0,
            encoded_bytes,
            is_keyframe,
        });
        idx += 1;
    }

    let snap = stats.snapshot();
    println!("\n--- Results ---");
    println!(
        "Frames       : submitted={} | decoded={} | keyframes={} | elapsed={:.2}s",
        snap.frames, decoded_frames, snap.keyframes, snap.elapsed_s
    );
    if matches!(source, CaptureSource::Wgc) {
        println!("WGC new      : {} (rest were static desktop repeats)", wgc_new_frames);
    }
    println!(
        "Throughput   : {:.2} fps | {:.2} Mbps (target {} fps / {} Mbps)",
        snap.effective_fps, snap.avg_bitrate_mbps, fps, bitrate_mbps
    );
    println!(
        "Capture (ms) : p50={:.3}  p95={:.3}  max={:.3}",
        snap.capture.p50_ms, snap.capture.p95_ms, snap.capture.max_ms
    );
    println!(
        "Convert (ms) : p50={:.3}  p95={:.3}  max={:.3}",
        snap.convert.p50_ms, snap.convert.p95_ms, snap.convert.max_ms
    );
    println!(
        "Encode  (ms) : p50={:.3}  p95={:.3}  max={:.3}",
        snap.encode.p50_ms, snap.encode.p95_ms, snap.encode.max_ms
    );
    println!(
        "Decode  (ms) : p50={:.3}  p95={:.3}  max={:.3}",
        snap.decode.p50_ms, snap.decode.p95_ms, snap.decode.max_ms
    );
    println!(
        "Total   (ms) : p50={:.3}  p95={:.3}  max={:.3}",
        snap.total.p50_ms, snap.total.p95_ms, snap.total.max_ms
    );
    Ok(())
}

struct PreviewApp {
    source: CaptureSource,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_mbps: u32,
    window: Option<Arc<Window>>,
    presenter: Option<NativeD3d11Presenter>,
    converter: Option<BgraToNv12Converter>,
    encoder: Option<D3d11HwEncoder>,
    decoder: Option<D3d11HwDecoder>,
    pattern: Option<GpuPatternGenerator>,
    wgc: Option<WgcCapturer>,
    started: Instant,
    last_title: Instant,
    stats: PipelineStats,
    idx: u64,
}

impl ApplicationHandler for PreviewApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("PrismCast Native D3D11 Preview")
            .with_inner_size(LogicalSize::new(1280.0, 720.0));
        let window = Arc::new(event_loop.create_window(attrs).expect("create_window failed"));

        let d3d = D3dContext::new().expect("D3dContext::new failed");
        let presenter = NativeD3d11Presenter::new(d3d.clone(), &window).expect("presenter init failed");
        let converter = BgraToNv12Converter::new(d3d.clone(), self.width, self.height).expect("converter init failed");
        let encoder = D3d11HwEncoder::new(d3d.clone(), self.codec, self.width, self.height, self.fps, self.bitrate_mbps)
            .expect("encoder init failed");
        let decoder = D3d11HwDecoder::new(d3d.clone(), self.codec).expect("decoder init failed");

        match self.source {
            CaptureSource::Pattern => {
                self.pattern = Some(GpuPatternGenerator::new(d3d, self.width, self.height).expect("pattern init failed"));
            }
            CaptureSource::Wgc => {
                self.wgc = Some(WgcCapturer::new_primary(d3d).expect("WGC init failed"));
            }
        }

        self.window = Some(window);
        self.presenter = Some(presenter);
        self.converter = Some(converter);
        self.encoder = Some(encoder);
        self.decoder = Some(decoder);
        self.started = Instant::now();
        self.last_title = Instant::now();
        event_loop.set_control_flow(ControlFlow::Poll);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(sz) => {
                if let Some(ref mut p) = self.presenter {
                    let _ = p.resize(sz.width, sz.height);
                }
            }
            WindowEvent::RedrawRequested => {
                let t0 = Instant::now();
                let (src_tex, sw, sh) = if let Some(ref mut p) = self.pattern {
                    match p.render_next(self.started.elapsed().as_secs_f32()) {
                        Ok(t) => (t.clone(), p.width, p.height),
                        Err(e) => {
                            tracing::error!("pattern render error: {e}");
                            return;
                        }
                    }
                } else if let Some(ref mut w) = self.wgc {
                    match w.grab_latest(Duration::from_millis(8)) {
                        Ok((t, sw, sh, _)) => (t, sw, sh),
                        Err(_) => return,
                    }
                } else {
                    return;
                };
                let t1 = Instant::now();

                let nv12 = match self.converter.as_mut().unwrap().convert(&src_tex, sw, sh) {
                    Ok(t) => t.clone(),
                    Err(e) => {
                        tracing::error!("convert error: {e}");
                        return;
                    }
                };
                let t2 = Instant::now();

                let packets = match self.encoder.as_mut().unwrap().encode_nv12(&nv12, self.idx == 0) {
                    Ok(pkts) => pkts,
                    Err(e) => {
                        tracing::error!("encode error: {e}");
                        return;
                    }
                };
                self.idx += 1;
                let t3 = Instant::now();

                let mut bytes = 0usize;
                let mut is_kf = false;
                let mut decoded_tex = None;
                for pkt in &packets {
                    bytes += pkt.data.len();
                    is_kf |= pkt.is_keyframe;
                    if let Ok(Some((tex, _, _))) = self.decoder.as_mut().unwrap().decode_packet(pkt) {
                        decoded_tex = Some(tex);
                    }
                }
                let t4 = Instant::now();

                if let Some(tex) = decoded_tex {
                    if let Err(e) = self.presenter.as_mut().unwrap().present_nv12(&tex) {
                        tracing::error!("present error: {e}");
                    }
                }
                let t5 = Instant::now();

                self.stats.record(FrameSample {
                    capture_ms: (t1 - t0).as_secs_f64() * 1000.0,
                    convert_ms: (t2 - t1).as_secs_f64() * 1000.0,
                    encode_ms: (t3 - t2).as_secs_f64() * 1000.0,
                    decode_ms: (t4 - t3).as_secs_f64() * 1000.0,
                    present_ms: (t5 - t4).as_secs_f64() * 1000.0,
                    total_ms: (t5 - t0).as_secs_f64() * 1000.0,
                    encoded_bytes: bytes,
                    is_keyframe: is_kf,
                });

                if self.last_title.elapsed() >= Duration::from_millis(500) {
                    let s = self.stats.snapshot();
                    if let Some(ref win) = self.window {
                        win.set_title(&format!(
                            "PrismCast | {} {}x{} | {:.1} fps | {:.1} Mbps | enc {:.2}ms dec {:.2}ms tot {:.2}ms",
                            self.codec.display_name(),
                            self.width,
                            self.height,
                            s.effective_fps,
                            s.avg_bitrate_mbps,
                            s.encode.p50_ms,
                            s.decode.p50_ms,
                            s.total.p50_ms,
                        ));
                    }
                    self.last_title = Instant::now();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(ref win) = self.window {
            win.request_redraw();
        }
    }
}

fn cmd_preview(
    source: CaptureSource,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_mbps: u32,
) -> Result<()> {
    let event_loop = EventLoop::new()?;
    let mut app = PreviewApp {
        source,
        codec,
        width,
        height,
        fps,
        bitrate_mbps,
        window: None,
        presenter: None,
        converter: None,
        encoder: None,
        decoder: None,
        pattern: None,
        wgc: None,
        started: Instant::now(),
        last_title: Instant::now(),
        stats: PipelineStats::new(240),
        idx: 0,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}
