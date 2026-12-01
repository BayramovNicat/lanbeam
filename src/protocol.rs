use std::io::{self, Read, Write};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

pub const DISCOVERY_PORT: u16 = 49777;
pub const STREAM_PORT: u16 = 49777;
pub const MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 77, 77);
pub const PROTOCOL_VERSION: u8 = 3;
pub const CLIENT_CAP_H264: u8 = 1 << 0;

const MAX_PACKET_SIZE: usize = 32 * 1024 * 1024;
const BEACON_MAGIC: &[u8; 4] = b"MWD1";
const PROBE_MAGIC: &[u8; 4] = b"MWP1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeaconPacket {
    pub session_id: u64,
    pub tcp_port: u16,
    pub width: u16,
    pub height: u16,
    pub hostname: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoveRect {
    pub src_x: u16,
    pub src_y: u16,
    pub dst_x: u16,
    pub dst_y: u16,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TileCodec {
    RawXrgb = 0,
    Lz4Rgb24 = 1,
    Jpeg = 2,
}

impl TileCodec {
    pub fn from_u8(v: u8) -> io::Result<Self> {
        match v {
            0 => Ok(Self::RawXrgb),
            1 => Ok(Self::Lz4Rgb24),
            2 => Ok(Self::Jpeg),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown tile codec: {v}"),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedTile {
    pub tx: u16,
    pub ty: u16,
    pub codec: TileCodec,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileRef<'a> {
    pub tx: u16,
    pub ty: u16,
    pub codec: TileCodec,
    pub data: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MouseBtn {
    Left = 0,
    Right = 1,
    Middle = 2,
    Back = 3,
    Forward = 4,
}

impl MouseBtn {
    pub fn from_u8(v: u8) -> io::Result<Self> {
        match v {
            0 => Ok(Self::Left),
            1 => Ok(Self::Right),
            2 => Ok(Self::Middle),
            3 => Ok(Self::Back),
            4 => Ok(Self::Forward),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown mouse button: {v}"),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ClipboardFormat {
    Text = 0,
    /// Payload: width (u32 le) + height (u32 le) + lz4_flex::compress_prepend_size(top-down BGRA)
    ImageBgraLz4 = 1,
}

impl ClipboardFormat {
    pub fn from_u8(v: u8) -> io::Result<Self> {
        match v {
            0 => Ok(Self::Text),
            1 => Ok(Self::ImageBgraLz4),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown clipboard format: {v}"),
            )),
        }
    }
}

pub const MAX_CLIPBOARD_BYTES: usize = 24 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMsg {
    Hello {
        width: u16,
        height: u16,
        hostname: String,
    },
    FrameUpdate {
        frame_id: u32,
        width: u16,
        height: u16,
        capture_us: u64,
        encode_us: u32,
        move_rects: Vec<MoveRect>,
        tiles: Vec<EncodedTile>,
    },
    ClipboardSet {
        format: ClipboardFormat,
        data: Vec<u8>,
    },
    VideoFrame {
        frame_id: u32,
        width: u16,
        height: u16,
        capture_us: u64,
        encode_us: u32,
        is_keyframe: bool,
        data: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMsgRef<'a> {
    Hello {
        width: u16,
        height: u16,
        hostname: String,
    },
    FrameUpdate {
        frame_id: u32,
        width: u16,
        height: u16,
        capture_us: u64,
        encode_us: u32,
        move_rects: Vec<MoveRect>,
        tiles: Vec<TileRef<'a>>,
    },
    ClipboardSet {
        format: ClipboardFormat,
        data: &'a [u8],
    },
    VideoFrame {
        frame_id: u32,
        width: u16,
        height: u16,
        capture_us: u64,
        encode_us: u32,
        is_keyframe: bool,
        data: &'a [u8],
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMsg {
    Hello {
        version: u8,
        capabilities: u8,
    },
    FrameAck {
        frame_id: u32,
        echo_capture_us: u64,
    },
    MouseMove {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: MouseBtn,
        pressed: bool,
    },
    MouseWheel {
        delta_x: i16,
        delta_y: i16,
    },
    KeyEvent {
        vk: u16,
        pressed: bool,
    },
    ClipboardSet {
        format: ClipboardFormat,
        data: Vec<u8>,
    },
}

pub fn encode_probe() -> [u8; 4] {
    *PROBE_MAGIC
}

pub fn is_probe(buf: &[u8]) -> bool {
    buf.len() >= 4 && &buf[..4] == PROBE_MAGIC
}

pub fn encode_beacon(b: &BeaconPacket) -> Vec<u8> {
    let name_bytes = b.hostname.as_bytes();
    let name_len = name_bytes.len().min(64);
    let mut out = Vec::with_capacity(4 + 8 + 2 + 2 + 2 + 1 + name_len);
    out.extend_from_slice(BEACON_MAGIC);
    out.extend_from_slice(&b.session_id.to_le_bytes());
    out.extend_from_slice(&b.tcp_port.to_le_bytes());
    out.extend_from_slice(&b.width.to_le_bytes());
    out.extend_from_slice(&b.height.to_le_bytes());
    out.push(name_len as u8);
    out.extend_from_slice(&name_bytes[..name_len]);
    out
}

pub fn decode_beacon(buf: &[u8]) -> Option<BeaconPacket> {
    if buf.len() < 19 || &buf[..4] != BEACON_MAGIC {
        return None;
    }
    let session_id = u64::from_le_bytes(buf[4..12].try_into().ok()?);
    let tcp_port = u16::from_le_bytes(buf[12..14].try_into().ok()?);
    let width = u16::from_le_bytes(buf[14..16].try_into().ok()?);
    let height = u16::from_le_bytes(buf[16..18].try_into().ok()?);
    let name_len = buf[18] as usize;
    if buf.len() < 19 + name_len {
        return None;
    }
    let hostname = String::from_utf8_lossy(&buf[19..19 + name_len]).into_owned();
    Some(BeaconPacket {
        session_id,
        tcp_port,
        width,
        height,
        hostname,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn serialize_frame_update_into(
    scratch: &mut Vec<u8>,
    frame_id: u32,
    width: u16,
    height: u16,
    capture_us: u64,
    encode_us: u32,
    move_rects: &[MoveRect],
    tiles: &[EncodedTile],
) {
    scratch.clear();
    scratch.extend_from_slice(&[0u8; 4]); // length placeholder
    scratch.push(0x02);
    scratch.extend_from_slice(&frame_id.to_le_bytes());
    scratch.extend_from_slice(&width.to_le_bytes());
    scratch.extend_from_slice(&height.to_le_bytes());
    scratch.extend_from_slice(&capture_us.to_le_bytes());
    scratch.extend_from_slice(&encode_us.to_le_bytes());
    let move_count = move_rects.len().min(u16::MAX as usize);
    scratch.extend_from_slice(&(move_count as u16).to_le_bytes());
    for mr in &move_rects[..move_count] {
        scratch.extend_from_slice(&mr.src_x.to_le_bytes());
        scratch.extend_from_slice(&mr.src_y.to_le_bytes());
        scratch.extend_from_slice(&mr.dst_x.to_le_bytes());
        scratch.extend_from_slice(&mr.dst_y.to_le_bytes());
        scratch.extend_from_slice(&mr.width.to_le_bytes());
        scratch.extend_from_slice(&mr.height.to_le_bytes());
    }
    scratch.extend_from_slice(&(tiles.len() as u32).to_le_bytes());
    for tile in tiles {
        scratch.extend_from_slice(&tile.tx.to_le_bytes());
        scratch.extend_from_slice(&tile.ty.to_le_bytes());
        scratch.push(tile.codec as u8);
        scratch.extend_from_slice(&(tile.data.len() as u32).to_le_bytes());
        scratch.extend_from_slice(&tile.data);
    }
    let payload_len = (scratch.len() - 4) as u32;
    scratch[..4].copy_from_slice(&payload_len.to_le_bytes());
}

#[allow(clippy::too_many_arguments)]
pub fn serialize_video_frame_into(
    scratch: &mut Vec<u8>,
    frame_id: u32,
    width: u16,
    height: u16,
    capture_us: u64,
    encode_us: u32,
    is_keyframe: bool,
    data: &[u8],
) {
    scratch.clear();
    scratch.extend_from_slice(&[0u8; 4]);
    scratch.push(0x04);
    scratch.extend_from_slice(&frame_id.to_le_bytes());
    scratch.extend_from_slice(&width.to_le_bytes());
    scratch.extend_from_slice(&height.to_le_bytes());
    scratch.extend_from_slice(&capture_us.to_le_bytes());
    scratch.extend_from_slice(&encode_us.to_le_bytes());
    scratch.push(u8::from(is_keyframe));
    scratch.extend_from_slice(&(data.len() as u32).to_le_bytes());
    scratch.extend_from_slice(data);
    let payload_len = (scratch.len() - 4) as u32;
    scratch[..4].copy_from_slice(&payload_len.to_le_bytes());
}

pub fn serialize_server_msg_into(scratch: &mut Vec<u8>, msg: &ServerMsg) {
    match msg {
        ServerMsg::FrameUpdate {
            frame_id,
            width,
            height,
            capture_us,
            encode_us,
            move_rects,
            tiles,
        } => {
            serialize_frame_update_into(
                scratch,
                *frame_id,
                *width,
                *height,
                *capture_us,
                *encode_us,
                move_rects,
                tiles,
            );
        }
        ServerMsg::VideoFrame {
            frame_id,
            width,
            height,
            capture_us,
            encode_us,
            is_keyframe,
            data,
        } => {
            serialize_video_frame_into(
                scratch,
                *frame_id,
                *width,
                *height,
                *capture_us,
                *encode_us,
                *is_keyframe,
                data,
            );
        }
        ServerMsg::Hello {
            width,
            height,
            hostname,
        } => {
            scratch.clear();
            scratch.extend_from_slice(&[0u8; 4]);
            scratch.push(0x01);
            scratch.extend_from_slice(&width.to_le_bytes());
            scratch.extend_from_slice(&height.to_le_bytes());
            let name_bytes = hostname.as_bytes();
            let name_len = name_bytes.len().min(64);
            scratch.push(name_len as u8);
            scratch.extend_from_slice(&name_bytes[..name_len]);
            let payload_len = (scratch.len() - 4) as u32;
            scratch[..4].copy_from_slice(&payload_len.to_le_bytes());
        }
        ServerMsg::ClipboardSet { format, data } => {
            scratch.clear();
            scratch.extend_from_slice(&[0u8; 4]);
            scratch.push(0x03);
            scratch.push(*format as u8);
            scratch.extend_from_slice(&(data.len() as u32).to_le_bytes());
            scratch.extend_from_slice(data);
            let payload_len = (scratch.len() - 4) as u32;
            scratch[..4].copy_from_slice(&payload_len.to_le_bytes());
        }
    }
}

pub fn write_server_msg<W: Write>(
    w: &mut W,
    msg: &ServerMsg,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    serialize_server_msg_into(scratch, msg);
    w.write_all(scratch)
}

pub fn read_server_msg_borrowed<'a, R: Read>(
    r: &mut R,
    scratch: &'a mut Vec<u8>,
) -> io::Result<ServerMsgRef<'a>> {
    let (msg, _, _) = read_server_msg_borrowed_timed(r, scratch)?;
    Ok(msg)
}

pub fn read_server_msg_borrowed_timed<'a, R: Read>(
    r: &mut R,
    scratch: &'a mut Vec<u8>,
) -> io::Result<(ServerMsgRef<'a>, u32, usize)> {
    let (payload, wire_us) = read_framed_payload_timed(r, scratch)?;
    let wire_bytes = payload.len() + 4;
    if payload.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "empty message"));
    }
    let mut cur = CursorReader::new(payload);
    let msg = match cur.read_u8()? {
        0x01 => {
            let width = cur.read_u16()?;
            let height = cur.read_u16()?;
            let name_len = cur.read_u8()? as usize;
            let name_bytes = cur.read_bytes(name_len)?;
            ServerMsgRef::Hello {
                width,
                height,
                hostname: String::from_utf8_lossy(name_bytes).into_owned(),
            }
        }
        0x02 => {
            let frame_id = cur.read_u32()?;
            let width = cur.read_u16()?;
            let height = cur.read_u16()?;
            let capture_us = cur.read_u64()?;
            let encode_us = cur.read_u32()?;
            let move_count = cur.read_u16()? as usize;
            let mut move_rects = Vec::with_capacity(move_count.min(1024));
            for _ in 0..move_count {
                let src_x = cur.read_u16()?;
                let src_y = cur.read_u16()?;
                let dst_x = cur.read_u16()?;
                let dst_y = cur.read_u16()?;
                let mw = cur.read_u16()?;
                let mh = cur.read_u16()?;
                move_rects.push(MoveRect {
                    src_x,
                    src_y,
                    dst_x,
                    dst_y,
                    width: mw,
                    height: mh,
                });
            }
            let tile_count = cur.read_u32()? as usize;
            let mut tiles = Vec::with_capacity(tile_count.min(16384));
            for _ in 0..tile_count {
                let tx = cur.read_u16()?;
                let ty = cur.read_u16()?;
                let codec = TileCodec::from_u8(cur.read_u8()?)?;
                let data_len = cur.read_u32()? as usize;
                let data = cur.read_bytes(data_len)?;
                tiles.push(TileRef {
                    tx,
                    ty,
                    codec,
                    data,
                });
            }
            ServerMsgRef::FrameUpdate {
                frame_id,
                width,
                height,
                capture_us,
                encode_us,
                move_rects,
                tiles,
            }
        }
        0x03 => {
            let format = ClipboardFormat::from_u8(cur.read_u8()?)?;
            let data_len = cur.read_u32()? as usize;
            if data_len > MAX_CLIPBOARD_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("clipboard payload too large: {data_len}"),
                ));
            }
            let data = cur.read_bytes(data_len)?;
            ServerMsgRef::ClipboardSet { format, data }
        }
        0x04 => {
            let frame_id = cur.read_u32()?;
            let width = cur.read_u16()?;
            let height = cur.read_u16()?;
            let capture_us = cur.read_u64()?;
            let encode_us = cur.read_u32()?;
            let is_keyframe = cur.read_u8()? != 0;
            let data_len = cur.read_u32()? as usize;
            let data = cur.read_bytes(data_len)?;
            ServerMsgRef::VideoFrame {
                frame_id,
                width,
                height,
                capture_us,
                encode_us,
                is_keyframe,
                data,
            }
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown server msg tag: {other}"),
            ));
        }
    };
    Ok((msg, wire_us, wire_bytes))
}

#[allow(dead_code)]
pub fn read_server_msg<R: Read>(r: &mut R, scratch: &mut Vec<u8>) -> io::Result<ServerMsg> {
    match read_server_msg_borrowed(r, scratch)? {
        ServerMsgRef::Hello {
            width,
            height,
            hostname,
        } => Ok(ServerMsg::Hello {
            width,
            height,
            hostname,
        }),
        ServerMsgRef::FrameUpdate {
            frame_id,
            width,
            height,
            capture_us,
            encode_us,
            move_rects,
            tiles,
        } => Ok(ServerMsg::FrameUpdate {
            frame_id,
            width,
            height,
            capture_us,
            encode_us,
            move_rects,
            tiles: tiles
                .into_iter()
                .map(|t| EncodedTile {
                    tx: t.tx,
                    ty: t.ty,
                    codec: t.codec,
                    data: t.data.to_vec(),
                })
                .collect(),
        }),
        ServerMsgRef::ClipboardSet { format, data } => Ok(ServerMsg::ClipboardSet {
            format,
            data: data.to_vec(),
        }),
        ServerMsgRef::VideoFrame {
            frame_id,
            width,
            height,
            capture_us,
            encode_us,
            is_keyframe,
            data,
        } => Ok(ServerMsg::VideoFrame {
            frame_id,
            width,
            height,
            capture_us,
            encode_us,
            is_keyframe,
            data: data.to_vec(),
        }),
    }
}

pub fn write_client_msg<W: Write>(
    w: &mut W,
    msg: &ClientMsg,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    scratch.clear();
    scratch.extend_from_slice(&[0u8; 4]);
    match msg {
        ClientMsg::Hello {
            version,
            capabilities,
        } => {
            scratch.push(0x10);
            scratch.push(*version);
            scratch.push(*capabilities);
        }
        ClientMsg::FrameAck {
            frame_id,
            echo_capture_us,
        } => {
            scratch.push(0x11);
            scratch.extend_from_slice(&frame_id.to_le_bytes());
            scratch.extend_from_slice(&echo_capture_us.to_le_bytes());
        }
        ClientMsg::MouseMove { x, y } => {
            scratch.push(0x12);
            scratch.extend_from_slice(&x.to_le_bytes());
            scratch.extend_from_slice(&y.to_le_bytes());
        }
        ClientMsg::MouseButton { button, pressed } => {
            scratch.push(0x13);
            scratch.push(*button as u8);
            scratch.push(u8::from(*pressed));
        }
        ClientMsg::MouseWheel { delta_x, delta_y } => {
            scratch.push(0x14);
            scratch.extend_from_slice(&delta_x.to_le_bytes());
            scratch.extend_from_slice(&delta_y.to_le_bytes());
        }
        ClientMsg::KeyEvent { vk, pressed } => {
            scratch.push(0x15);
            scratch.extend_from_slice(&vk.to_le_bytes());
            scratch.push(u8::from(*pressed));
        }
        ClientMsg::ClipboardSet { format, data } => {
            scratch.push(0x16);
            scratch.push(*format as u8);
            scratch.extend_from_slice(&(data.len() as u32).to_le_bytes());
            scratch.extend_from_slice(data);
        }
    }
    let payload_len = (scratch.len() - 4) as u32;
    scratch[..4].copy_from_slice(&payload_len.to_le_bytes());
    w.write_all(scratch)
}

pub fn read_client_msg<R: Read>(r: &mut R, scratch: &mut Vec<u8>) -> io::Result<ClientMsg> {
    let (payload, _) = read_framed_payload_timed(r, scratch)?;
    let mut cur = CursorReader::new(payload);
    match cur.read_u8()? {
        0x10 => Ok(ClientMsg::Hello {
            version: cur.read_u8()?,
            capabilities: cur.read_u8()?,
        }),
        0x11 => Ok(ClientMsg::FrameAck {
            frame_id: cur.read_u32()?,
            echo_capture_us: cur.read_u64()?,
        }),
        0x12 => Ok(ClientMsg::MouseMove {
            x: cur.read_u16()?,
            y: cur.read_u16()?,
        }),
        0x13 => Ok(ClientMsg::MouseButton {
            button: MouseBtn::from_u8(cur.read_u8()?)?,
            pressed: cur.read_u8()? != 0,
        }),
        0x14 => Ok(ClientMsg::MouseWheel {
            delta_x: cur.read_i16()?,
            delta_y: cur.read_i16()?,
        }),
        0x15 => Ok(ClientMsg::KeyEvent {
            vk: cur.read_u16()?,
            pressed: cur.read_u8()? != 0,
        }),
        0x16 => {
            let format = ClipboardFormat::from_u8(cur.read_u8()?)?;
            let data_len = cur.read_u32()? as usize;
            if data_len > MAX_CLIPBOARD_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("clipboard payload too large: {data_len}"),
                ));
            }
            let data = cur.read_bytes(data_len)?.to_vec();
            Ok(ClientMsg::ClipboardSet { format, data })
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown client msg tag: {other}"),
        )),
    }
}

const STALL_TIMEOUT: Duration = Duration::from_secs(10);

fn read_framed_payload_timed<'a, R: Read>(
    r: &mut R,
    scratch: &'a mut Vec<u8>,
) -> io::Result<(&'a [u8], u32)> {
    let mut len_buf = [0u8; 4];
    let mut hdr_pos = 0usize;
    let mut last_progress = Instant::now();
    while hdr_pos < 4 {
        match r.read(&mut len_buf[hdr_pos..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof reading frame header",
                ));
            }
            Ok(n) => {
                hdr_pos += n;
                last_progress = Instant::now();
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                if hdr_pos == 0 {
                    // Stream is still aligned on a frame boundary; let caller check stop flags.
                    return Err(e);
                }
                if last_progress.elapsed() >= STALL_TIMEOUT {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "stalled mid-frame header",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }

    let t_payload = Instant::now();
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_PACKET_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length: {len}"),
        ));
    }
    scratch.resize(len, 0);
    read_exact_resuming(r, scratch)?;
    let wire_us = t_payload.elapsed().as_micros().min(u32::MAX as u128) as u32;
    Ok((scratch.as_slice(), wire_us))
}

fn read_exact_resuming<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<()> {
    let mut pos = 0usize;
    let mut last_progress = Instant::now();
    while pos < buf.len() {
        match r.read(&mut buf[pos..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof reading frame payload",
                ));
            }
            Ok(n) => {
                pos += n;
                last_progress = Instant::now();
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                if last_progress.elapsed() >= STALL_TIMEOUT {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "stalled mid-frame payload",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

struct CursorReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> CursorReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated packet"));
        }
        let slice = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> io::Result<u16> {
        let b = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_i16(&mut self) -> io::Result<i16> {
        let b = self.read_bytes(2)?;
        Ok(i16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> io::Result<u64> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
}

pub fn encode_clipboard_image(width: u32, height: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if bgra.len() != expected {
        return None;
    }
    let compressed = lz4_flex::compress_prepend_size(bgra);
    if 8 + compressed.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(8 + compressed.len());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&compressed);
    Some(out)
}

pub fn decode_clipboard_image(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if data.len() < 12 {
        return None;
    }
    let width = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let height = u32::from_le_bytes(data[4..8].try_into().ok()?);
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if expected > 128 * 1024 * 1024 {
        return None;
    }
    let bgra = lz4_flex::decompress_size_prepended(&data[8..]).ok()?;
    if bgra.len() != expected {
        return None;
    }
    Some((width, height, bgra))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn beacon_roundtrip() {
        let b = BeaconPacket {
            session_id: 0x1234_5678_9abc_def0,
            tcp_port: 49777,
            width: 1920,
            height: 1080,
            hostname: "WIN10-GAMING".into(),
        };
        let bytes = encode_beacon(&b);
        let decoded = decode_beacon(&bytes).expect("valid beacon");
        assert_eq!(b, decoded);
        assert!(decode_beacon(b"BAD123").is_none());
    }

    #[test]
    fn server_and_client_msg_roundtrip() {
        assert_eq!(PROTOCOL_VERSION, 3);
        let mut buf = Vec::new();
        let mut scratch = Vec::new();
        let srv_msgs = vec![
            ServerMsg::Hello {
                width: 2560,
                height: 1440,
                hostname: "DESKTOP-TEST".into(),
            },
            ServerMsg::FrameUpdate {
                frame_id: 42,
                width: 2560,
                height: 1440,
                capture_us: 123_456_789,
                encode_us: 1450,
                move_rects: vec![MoveRect {
                    src_x: 10,
                    src_y: 120,
                    dst_x: 10,
                    dst_y: 20,
                    width: 800,
                    height: 600,
                }],
                tiles: vec![EncodedTile {
                    tx: 3,
                    ty: 7,
                    codec: TileCodec::Lz4Rgb24,
                    data: vec![1, 2, 3, 4, 5],
                }],
            },
            ServerMsg::VideoFrame {
                frame_id: 43,
                width: 1920,
                height: 1080,
                capture_us: 123_473_456,
                encode_us: 2100,
                is_keyframe: true,
                data: vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x28],
            },
            ServerMsg::ClipboardSet {
                format: ClipboardFormat::Text,
                data: b"hello from win".to_vec(),
            },
        ];
        for m in &srv_msgs {
            write_server_msg(&mut buf, m, &mut scratch).unwrap();
        }
        let mut cur = Cursor::new(&buf);
        let mut rscratch = Vec::new();
        for expected in &srv_msgs {
            let got = read_server_msg(&mut cur, &mut rscratch).unwrap();
            assert_eq!(expected, &got);
        }

        // Verify zero-copy borrowed reader on FrameUpdate
        let mut cur2 = Cursor::new(&buf);
        let _ = read_server_msg_borrowed(&mut cur2, &mut rscratch).unwrap();
        match read_server_msg_borrowed(&mut cur2, &mut rscratch).unwrap() {
            ServerMsgRef::FrameUpdate {
                frame_id,
                capture_us,
                encode_us,
                move_rects,
                tiles,
                ..
            } => {
                assert_eq!(frame_id, 42);
                assert_eq!(capture_us, 123_456_789);
                assert_eq!(encode_us, 1450);
                assert_eq!(move_rects.len(), 1);
                assert_eq!(tiles.len(), 1);
                assert_eq!(tiles[0].data, &[1, 2, 3, 4, 5]);
            }
            other => panic!("unexpected borrowed msg: {other:?}"),
        }
        match read_server_msg_borrowed(&mut cur2, &mut rscratch).unwrap() {
            ServerMsgRef::VideoFrame {
                frame_id,
                is_keyframe,
                data,
                ..
            } => {
                assert_eq!(frame_id, 43);
                assert!(is_keyframe);
                assert_eq!(data, &[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x28]);
            }
            other => panic!("unexpected borrowed video msg: {other:?}"),
        }

        buf.clear();
        let cli_msgs = vec![
            ClientMsg::Hello {
                version: PROTOCOL_VERSION,
                capabilities: CLIENT_CAP_H264,
            },
            ClientMsg::FrameAck {
                frame_id: 42,
                echo_capture_us: 123_456_789,
            },
            ClientMsg::MouseMove { x: 100, y: 200 },
            ClientMsg::MouseButton {
                button: MouseBtn::Right,
                pressed: true,
            },
            ClientMsg::MouseWheel {
                delta_x: -120,
                delta_y: 240,
            },
            ClientMsg::KeyEvent {
                vk: 0x41,
                pressed: false,
            },
            ClientMsg::ClipboardSet {
                format: ClipboardFormat::ImageBgraLz4,
                data: encode_clipboard_image(2, 2, &[0xAA; 16]).unwrap(),
            },
        ];
        for m in &cli_msgs {
            write_client_msg(&mut buf, m, &mut scratch).unwrap();
        }
        let mut cur = Cursor::new(&buf);
        for expected in &cli_msgs {
            let got = read_client_msg(&mut cur, &mut rscratch).unwrap();
            assert_eq!(expected, &got);
        }
    }

    #[test]
    fn timeout_mid_header_and_mid_payload_never_desyncs() {
        struct ChunkyTimeoutReader {
            data: Vec<u8>,
            pos: usize,
            timeout_at: Vec<usize>,
        }

        impl Read for ChunkyTimeoutReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if let Some(idx) = self.timeout_at.iter().position(|&p| p == self.pos) {
                    self.timeout_at.remove(idx);
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "simulated timeout"));
                }
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let next_stop = self
                    .timeout_at
                    .iter()
                    .copied()
                    .filter(|&p| p > self.pos)
                    .min()
                    .unwrap_or(self.data.len());
                let avail = (next_stop - self.pos).min(out.len()).min(3);
                out[..avail].copy_from_slice(&self.data[self.pos..self.pos + avail]);
                self.pos += avail;
                Ok(avail)
            }
        }

        let msgs = vec![
            ServerMsg::FrameUpdate {
                frame_id: 1,
                width: 1920,
                height: 1080,
                capture_us: 1000,
                encode_us: 500,
                move_rects: vec![],
                tiles: vec![EncodedTile {
                    tx: 0,
                    ty: 0,
                    codec: TileCodec::Lz4Rgb24,
                    data: vec![0xAB; 64],
                }],
            },
            ServerMsg::FrameUpdate {
                frame_id: 2,
                width: 1920,
                height: 1080,
                capture_us: 2000,
                encode_us: 600,
                move_rects: vec![],
                tiles: vec![EncodedTile {
                    tx: 1,
                    ty: 2,
                    codec: TileCodec::Jpeg,
                    data: vec![0xCD; 48],
                }],
            },
        ];

        let mut wire = Vec::new();
        let mut wscratch = Vec::new();
        for m in &msgs {
            write_server_msg(&mut wire, m, &mut wscratch).unwrap();
        }
        let msg1_len = {
            let mut tmp = Vec::new();
            write_server_msg(&mut tmp, &msgs[0], &mut wscratch).unwrap();
            tmp.len()
        };

        // Inject timeouts: at byte 0 (clean boundary), byte 2 (mid-header),
        // byte 30 (mid-payload of msg 1), and msg1_len + 2 (mid-header of msg 2).
        let mut reader = ChunkyTimeoutReader {
            data: wire,
            pos: 0,
            timeout_at: vec![0, 2, 30, msg1_len + 2],
        };
        let mut rscratch = Vec::new();

        // First call at byte 0 returns TimedOut cleanly on frame boundary
        let err = read_server_msg_borrowed(&mut reader, &mut rscratch).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        // Subsequent calls resume mid-header and mid-payload without desyncing
        match read_server_msg_borrowed(&mut reader, &mut rscratch).unwrap() {
            ServerMsgRef::FrameUpdate { frame_id, tiles, .. } => {
                assert_eq!(frame_id, 1);
                assert_eq!(tiles.len(), 1);
                assert_eq!(tiles[0].data, &[0xAB; 64]);
            }
            other => panic!("unexpected msg 1: {other:?}"),
        }
        match read_server_msg_borrowed(&mut reader, &mut rscratch).unwrap() {
            ServerMsgRef::FrameUpdate { frame_id, tiles, .. } => {
                assert_eq!(frame_id, 2);
                assert_eq!(tiles.len(), 1);
                assert_eq!(tiles[0].data, &[0xCD; 48]);
            }
            other => panic!("unexpected msg 2: {other:?}"),
        }
    }
}
