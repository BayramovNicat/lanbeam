# lanbeam

Ultra-lightweight, single-binary Rust LAN screen broadcast and remote input tool for **Windows 10 Home** and **macOS**.

Launch on Windows to share your screen; launch the same binary on macOS to auto-discover your Windows PC on the local network and connect with one click.

## Highlights

- **All-in-one binary (~1 MB release):** No separate server/client apps, no FFmpeg, no WebView, and no GPU framework bloat (`winit` + `softbuffer`).
- **Near-zero idle overhead:** Lobby sleeps with `ControlFlow::Wait`; sharing on Windows stays at 0% capture CPU until a viewer actually connects.
- **Fast LAN streaming:**
  - **DXGI Desktop Duplication** (`IDXGIOutputDuplication` with dirty-rect readback and GDI `BitBlt` fallback) on Windows 10.
  - **`64x64` tile hashing** skips unchanged screen regions.
  - **Hybrid codec:** lossless `lz4_flex` for sharp text/UI and `jpeg-encoder` / `zune-jpeg` fallback for video/photo motion.
  - **2-frame `FrameAck` flow control** over `TCP_NODELAY` prevents Wi-Fi bufferbloat.
- **Auto-discovery:** UDP broadcast + multicast beacons on port `49777` (with a direct `IP:Port` fallback).
- **Remote control:** Forwards mouse movement, clicks, scroll wheel, and keyboard input via Win32 `SendInput` (with automatic key-release on disconnect).

## Quick Start

### Prerequisites

- [Rust toolchain](https://rustup.rs/) (Edition 2024 / `rustc` 1.85+)

### 1. Windows 10 Home (Host)

```powershell
git clone https://github.com/BayramovNicat/lanbeam.git
cd lanbeam
cargo build --release
.\target\release\lanbeam.exe
```

1. Allow Private Network firewall access if Windows Defender prompts.
2. Click **Start Sharing**.

### 2. macOS (Viewer)

```bash
git clone https://github.com/BayramovNicat/lanbeam.git
cd lanbeam
cargo build --release
./target/release/lanbeam
```

Or build a standalone `dist/LanBeam.app` bundle (with app icon & `Info.plist`):

```bash
bash scripts/package_macos.sh
open dist/LanBeam.app
```

1. Your Windows PC appears automatically under **Discovered Devices** — click it to connect.
2. Move your cursor to the **bottom edge** of the viewer window to reveal the toolbar:
   - **Disconnect**
   - **Cmd->Ctrl** toggle (maps macOS `Cmd` to Windows `Ctrl`)
   - **Fit / 1:1** scaling toggle

### Local macOS Demo Mode

To test discovery and streaming locally on one Mac without a Windows machine:

```bash
# Terminal 1 (demo host)
cargo run --release -- --demo-share

# Terminal 2 (viewer on alternate UDP/TCP port or direct-connect to 127.0.0.1:49777)
cargo run --release -- --port 49778
```

## Scripts (`package.json`)

| Command | Action |
| :--- | :--- |
| `npm run dev` | Run debug build (`cargo run`) |
| `npm start` | Run release build (`cargo run --release`) |
| `npm run build` | Build release binary (`cargo build --release`) |
| `npm run share:demo` | Launch demo host (`--demo-share`) |
| `npm test` | Run unit & loopback integration tests |
| `npm run lint` | Run `cargo clippy --all-targets -- -D warnings` |
| `npm run check` | Run `lint` and `test` |
