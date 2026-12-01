use crate::codec::{TileDecoder, TileEncoder, apply_move_rects_bgra, apply_move_rects_u32};
use crate::platform::Rect;
use crate::protocol::{MoveRect, TileCodec, serialize_frame_update_into};
use crate::ui_draw::{blit_scaled_xrgb, compute_viewport};
use crate::viewer::{FrameMetrics, ViewerSession};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub fn run_local_bench() {
    println!("=== LanBeam Local Performance Benchmark (1920x1080) ===");
    let w = 1920u16;
    let h = 1080u16;
    let stride = w as usize * 4;
    let mut bgra = vec![0u8; stride * h as usize];

    // Synthetic desktop: flat dark IDE background + crisp grid lines + textured panel.
    for y in 0..h as usize {
        for x in 0..w as usize {
            let off = y * stride + x * 4;
            if x > 1400 && y > 100 && y < 700 {
                // Textured panel
                let v = ((x * 13 + y * 29) ^ (x >> 2)) as u8;
                bgra[off] = v;
                bgra[off + 1] = v.wrapping_mul(3);
                bgra[off + 2] = v.wrapping_add(40);
            } else if y % 24 == 0 || (x % 96 == 0 && y % 2 == 0) {
                // Crisp text-like lines
                bgra[off] = 220;
                bgra[off + 1] = 225;
                bgra[off + 2] = 230;
            } else {
                bgra[off] = 28;
                bgra[off + 1] = 22;
                bgra[off + 2] = 18;
            }
            bgra[off + 3] = 255;
        }
    }

    let mut enc = TileEncoder::new();
    let mut dec = TileDecoder::new();
    let mut fb = vec![0u32; w as usize * h as usize];
    let mut pkt = Vec::with_capacity(256 * 1024);

    // 1. Keyframe
    let t0 = Instant::now();
    let tiles_key = enc.encode_frame(&bgra, stride, w, h, &[], &[], true);
    let enc_key_ms = t0.elapsed().as_secs_f64() * 1000.0;
    serialize_frame_update_into(&mut pkt, 1, w, h, 0, 0, &[], &tiles_key);
    let key_kb = pkt.len() as f64 / 1024.0;
    let t1 = Instant::now();
    dec.decode_tiles(&tiles_key, &mut fb, w, h);
    let dec_key_ms = t1.elapsed().as_secs_f64() * 1000.0;
    println!(
        "1) Desktop Keyframe : tiles={:3} | size={:7.1} KB | enc={:5.2} ms | dec={:5.2} ms",
        tiles_key.len(),
        key_kb,
        enc_key_ms,
        dec_key_ms
    );

    // 2. Simulated 60px vertical scroll with DXGI MoveRect
    let mr = MoveRect {
        src_x: 0,
        src_y: 60,
        dst_x: 0,
        dst_y: 0,
        width: w,
        height: h - 60,
    };
    let dirty_strip = [Rect {
        left: 0,
        top: (h - 60) as i32,
        right: w as i32,
        bottom: h as i32,
    }];
    apply_move_rects_bgra(&mut bgra, stride, w, h, &[mr]);
    for y in (h as usize - 60)..h as usize {
        for x in 0..w as usize {
            let off = y * stride + x * 4;
            bgra[off] = ((x + y) & 0xff) as u8;
            bgra[off + 1] = 140;
            bgra[off + 2] = 60;
        }
    }
    let t0 = Instant::now();
    let tiles_scroll = enc.encode_frame(&bgra, stride, w, h, &[mr], &dirty_strip, false);
    let enc_scroll_ms = t0.elapsed().as_secs_f64() * 1000.0;
    serialize_frame_update_into(&mut pkt, 2, w, h, 0, 0, &[mr], &tiles_scroll);
    let scroll_kb = pkt.len() as f64 / 1024.0;
    let t1 = Instant::now();
    apply_move_rects_u32(&mut fb, w, h, &[mr]);
    dec.decode_tiles(&tiles_scroll, &mut fb, w, h);
    let dec_scroll_ms = t1.elapsed().as_secs_f64() * 1000.0;
    println!(
        "2) Scroll (MoveRect): tiles={:3} | size={:7.1} KB | enc={:5.2} ms | dec={:5.2} ms",
        tiles_scroll.len(),
        scroll_kb,
        enc_scroll_ms,
        dec_scroll_ms
    );

    // 3. Full-screen high-entropy burst (>96 tiles -> adaptive 4:2:0 JPEG Q82)
    let mut seed: u32 = 0xCAFE_BABE;
    for px in bgra.as_chunks_mut::<4>().0.iter_mut() {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        px[0] = (seed & 0xff) as u8;
        px[1] = ((seed >> 8) & 0xff) as u8;
        px[2] = ((seed >> 16) & 0xff) as u8;
    }
    let full = [Rect {
        left: 0,
        top: 0,
        right: w as i32,
        bottom: h as i32,
    }];
    let t0 = Instant::now();
    let tiles_burst = enc.encode_frame(&bgra, stride, w, h, &[], &full, false);
    let enc_burst_ms = t0.elapsed().as_secs_f64() * 1000.0;
    serialize_frame_update_into(&mut pkt, 3, w, h, 0, 0, &[], &tiles_burst);
    let burst_kb = pkt.len() as f64 / 1024.0;
    let jpeg_cnt = tiles_burst.iter().filter(|t| t.codec == TileCodec::Jpeg).count();
    let t1 = Instant::now();
    dec.decode_tiles(&tiles_burst, &mut fb, w, h);
    let dec_burst_ms = t1.elapsed().as_secs_f64() * 1000.0;
    println!(
        "3) Full-Screen Burst: tiles={:3} (jpeg={:3}) | size={:7.1} KB | enc={:5.2} ms | dec={:5.2} ms",
        tiles_burst.len(),
        jpeg_cnt,
        burst_kb,
        enc_burst_ms,
        dec_burst_ms
    );

    // 4. Scaling 1920x1080 -> 2560x1440 (CPU vs Metal GPU)
    let dst_w = 2560usize;
    let dst_h = 1440usize;
    let mut dst_buf = vec![0u32; dst_w * dst_h];
    let vp = compute_viewport(dst_w, dst_h, w as usize, h as usize, true);
    blit_scaled_xrgb(&mut dst_buf, dst_w, dst_h, &fb, w as usize, h as usize, vp, None);
    let cpu_iters = 10;
    let t_cpu = Instant::now();
    for _ in 0..cpu_iters {
        blit_scaled_xrgb(&mut dst_buf, dst_w, dst_h, &fb, w as usize, h as usize, vp, None);
    }
    let cpu_ms = (t_cpu.elapsed().as_secs_f64() * 1000.0) / cpu_iters as f64;
    println!(
        "4) CPU Catmull-Rom  (1080p -> 2560x1440): {:6.2} ms/frame (max {:.1} fps)",
        cpu_ms,
        1000.0 / cpu_ms
    );

    #[cfg(target_os = "macos")]
    {
        match crate::metal_presenter::benchmark_metal_catmull(
            w as u32,
            h as u32,
            dst_w as u32,
            dst_h as u32,
            30,
        ) {
            Ok((upload_ms, gpu_ms)) => {
                let total = upload_ms + gpu_ms;
                println!(
                    "5) Metal GPU Catmull(1080p -> 2560x1440): upload={:5.2} ms + render={:5.2} ms = {:5.2} ms/frame (max {:.1} fps)",
                    upload_ms,
                    gpu_ms,
                    total,
                    1000.0 / total.max(0.001)
                );
            }
            Err(e) => println!("5) Metal GPU benchmark skipped: {e}"),
        }
    }
}

pub fn run_live_bench(addr: SocketAddr, seconds: u64) -> io::Result<()> {
    let seconds = seconds.max(1);
    println!("Connecting to LanBeam host {addr} for {seconds}s live benchmark...");

    let metrics: Arc<Mutex<Vec<FrameMetrics>>> = Arc::new(Mutex::new(Vec::with_capacity(1024)));
    let per_sec_counts: Arc<Mutex<Vec<(u16, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let sec_start = Arc::new(Mutex::new((Instant::now(), 0u16, 0u64)));

    let m_ref = Arc::clone(&metrics);
    let ps_ref = Arc::clone(&per_sec_counts);
    let ss_ref = Arc::clone(&sec_start);

    let t_conn = Instant::now();
    let session = ViewerSession::connect_with_metrics(
        addr,
        || {},
        move |fm| {
            if let Ok(mut s) = ss_ref.lock() {
                s.1 = s.1.saturating_add(1);
                s.2 += fm.wire_bytes as u64;
                if s.0.elapsed() >= Duration::from_secs(1) {
                    if let Ok(mut ps) = ps_ref.lock() {
                        ps.push((s.1, s.2));
                    }
                    *s = (Instant::now(), 0, 0);
                }
            }
            if let Ok(mut m) = m_ref.lock() {
                m.push(fm);
            }
        },
    )?;
    let conn_ms = t_conn.elapsed().as_secs_f64() * 1000.0;

    let (hostname, sw, sh) = {
        let fb = session.fb.lock().map_err(|_| io::Error::other("fb poisoned"))?;
        (fb.hostname.clone(), fb.width, fb.height)
    };
    println!("Connected to {hostname} ({sw}x{sh}) in {conn_ms:.2} ms. Streaming...");

    let run_start = Instant::now();
    while run_start.elapsed() < Duration::from_secs(seconds) {
        thread::sleep(Duration::from_millis(100));
        if let Ok(fb) = session.fb.lock()
            && !fb.connected
        {
            println!(
                "Stream disconnected early: {}",
                fb.error.as_deref().unwrap_or("unknown")
            );
            break;
        }
    }
    let elapsed_s = run_start.elapsed().as_secs_f64().max(0.001);
    drop(session);

    let list = metrics.lock().map(|g| g.clone()).unwrap_or_default();
    let sec_buckets = per_sec_counts.lock().map(|g| g.clone()).unwrap_or_default();
    if list.is_empty() {
        println!("No frames received during {elapsed_s:.2}s window (screen may be completely idle).");
        return Ok(());
    }

    let total_frames = list.len();
    let total_bytes: u64 = list.iter().map(|f| f.wire_bytes as u64).sum();
    let avg_fps = total_frames as f64 / elapsed_s;
    let avg_mbps = (total_bytes as f64 * 8.0) / (elapsed_s * 1_000_000.0);

    let peak_fps = sec_buckets.iter().map(|b| b.0).max().unwrap_or(total_frames as u16);
    let peak_mbps = sec_buckets
        .iter()
        .map(|b| (b.1 as f64 * 8.0) / 1_000_000.0)
        .fold(avg_mbps, f64::max);

    let mut sizes_kb: Vec<f64> = list.iter().map(|f| f.wire_bytes as f64 / 1024.0).collect();
    let mut enc_ms: Vec<f64> = list.iter().map(|f| f.host_encode_us as f64 / 1000.0).collect();
    let mut wire_ms: Vec<f64> = list.iter().map(|f| f.wire_recv_us as f64 / 1000.0).collect();
    let mut dec_ms: Vec<f64> = list.iter().map(|f| f.decode_us as f64 / 1000.0).collect();

    let total_moves: u64 = list.iter().map(|f| f.move_rect_count as u64).sum();
    let total_lz4: u64 = list.iter().map(|f| f.lz4_tile_count as u64).sum();
    let total_jpeg: u64 = list.iter().map(|f| f.jpeg_tile_count as u64).sum();
    let total_raw: u64 = list.iter().map(|f| f.raw_tile_count as u64).sum();
    let total_h264: u64 = list.iter().filter(|f| f.h264_frame).count() as u64;

    println!("\n=== Live Benchmark Results ({hostname} {sw}x{sh}, {elapsed_s:.2}s) ===");
    println!("Throughput : {total_frames} frames | avg={avg_fps:.1} fps | peak={peak_fps} fps");
    println!(
        "Bandwidth  : {:.2} MB total | avg={avg_mbps:.2} Mbps | peak={peak_mbps:.2} Mbps",
        total_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "Frame Size : avg={:.1} KB | p95={:.1} KB | max={:.1} KB",
        mean(&sizes_kb),
        percentile(&mut sizes_kb, 0.95),
        sizes_kb.iter().copied().fold(0.0, f64::max)
    );
    println!(
        "Codec Mix  : H264={total_h264} frames | MoveRects={total_moves} | LZ4={total_lz4} | JPEG={total_jpeg} | Raw={total_raw}"
    );
    println!(
        "Host Encode: avg={:.2} ms | p95={:.2} ms",
        mean(&enc_ms),
        percentile(&mut enc_ms, 0.95)
    );
    println!(
        "Wire Recv  : avg={:.2} ms | p95={:.2} ms",
        mean(&wire_ms),
        percentile(&mut wire_ms, 0.95)
    );
    println!(
        "View Decode: avg={:.2} ms | p95={:.2} ms",
        mean(&dec_ms),
        percentile(&mut dec_ms, 0.95)
    );

    #[cfg(target_os = "macos")]
    if sw > 0
        && sh > 0
        && let Ok((up_ms, gpu_ms)) =
            crate::metal_presenter::benchmark_metal_catmull(sw as u32, sh as u32, 2560, 1440, 20)
    {
        println!(
            "Metal Scale: upload={up_ms:.2} ms + Catmull-Rom={gpu_ms:.2} ms ({sw}x{sh} -> 2560x1440)"
        );
    }

    Ok(())
}

fn mean(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.iter().sum::<f64>() / vals.len() as f64
}

fn percentile(vals: &mut [f64], p: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let idx = ((vals.len() as f64 - 1.0) * p).round() as usize;
    vals[idx.min(vals.len() - 1)]
}
