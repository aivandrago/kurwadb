//! The wire: frames as in the store's log, `[u32 len][u32 crc32(payload)][payload]` (little-endian), with
//! `payload = [u8 kind][u64 request id][body]`. Peers send postcard bodies, clients JSON bodies (ADR 0016 §5.2).

use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const MAX_FRAME: usize = 64 << 20;

/// A peer request (postcard `PeerReq`) and its answer (`PeerResp`).
pub const PEER_REQ: u8 = 1;
pub const PEER_RESP: u8 = 2;
/// A snapshot: begin (postcard (vote, meta, size)), chunks of bytes, end; then a `PEER_RESP`.
pub const SNAP_BEGIN: u8 = 3;
pub const SNAP_CHUNK: u8 = 4;
pub const SNAP_END: u8 = 5;
/// A client request (JSON) and its answer (JSON).
pub const CLIENT_REQ: u8 = 6;
pub const CLIENT_RESP: u8 = 7;

pub fn encode(kind: u8, id: u64, body: &[u8]) -> Vec<u8> {
    let len = 9 + body.len();
    let mut f = Vec::with_capacity(8 + len);
    f.extend_from_slice(&(len as u32).to_le_bytes());
    f.extend_from_slice(&[0u8; 4]);
    f.push(kind);
    f.extend_from_slice(&id.to_le_bytes());
    f.extend_from_slice(body);
    let crc = crc32fast::hash(&f[8..]);
    f[4..8].copy_from_slice(&crc.to_le_bytes());
    f
}

pub async fn write<W: AsyncWriteExt + Unpin>(w: &mut W, kind: u8, id: u64, body: &[u8]) -> std::io::Result<()> {
    w.write_all(&encode(kind, id, body)).await
}

/// Read one frame: (kind, id, body). `Ok(None)` at a clean end of the stream.
pub async fn read<R: AsyncReadExt + Unpin>(r: &mut R) -> std::io::Result<Option<(u8, u64, Vec<u8>)>> {
    let mut h = [0u8; 8];
    match r.read_exact(&mut h).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(h[0..4].try_into().unwrap()) as usize;
    let crc = u32::from_le_bytes(h[4..8].try_into().unwrap());
    if !(9..=MAX_FRAME).contains(&len) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("a frame of {len} bytes")));
    }
    let mut p = vec![0u8; len];
    r.read_exact(&mut p).await?;
    if crc32fast::hash(&p) != crc {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame checksum does not match"));
    }
    let kind = p[0];
    let id = u64::from_le_bytes(p[1..9].try_into().unwrap());
    p.drain(..9);
    Ok(Some((kind, id, p)))
}
