//! 极简 WebSocket（RFC 6455 服务端）：只做文本帧 + ping/pong/close，不做分片与压缩。
//! 握手用的 SHA-1 / Base64 都在本文件里自实现或用轻量库完成，不引第三方 WebSocket 框架。

use std::io;

use base64::Engine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// 单帧载荷上限（1 MiB）。
pub const MAX_FRAME_LEN: usize = 1 << 20;

/// 一帧数据：opcode + 载荷。文本帧 opcode=1。
#[derive(Clone, Debug)]
pub struct WsFrame {
    pub opcode: u8,
    pub data: Vec<u8>,
}

/// 计算 `Sec-WebSocket-Accept = base64(sha1(key + GUID))`。
pub fn accept_key(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(sha1(&input))
}

/// 判断逗号分隔的头里是否含有某个 token（大小写不敏感）。
pub fn header_has_token(header: &str, token: &str) -> bool {
    header
        .split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(token))
}

/// 读一帧（服务端方向）。客户端发来的帧必须带掩码。
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<WsFrame> {
    let mut head = [0u8; 2];
    r.read_exact(&mut head).await?;
    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;
    let mut length = (head[1] & 0x7f) as usize;

    match length {
        126 => {
            let mut ext = [0u8; 2];
            r.read_exact(&mut ext).await?;
            length = u16::from_be_bytes(ext) as usize;
        }
        127 => {
            let mut ext = [0u8; 8];
            r.read_exact(&mut ext).await?;
            let v = u64::from_be_bytes(ext);
            if v > MAX_FRAME_LEN as u64 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "帧太大"));
            }
            length = v as usize;
        }
        _ => {}
    }
    if length > MAX_FRAME_LEN {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "帧太大"));
    }

    let mut mask = [0u8; 4];
    if masked {
        r.read_exact(&mut mask).await?;
    }
    let mut payload = vec![0u8; length];
    r.read_exact(&mut payload).await?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok(WsFrame {
        opcode,
        data: payload,
    })
}

/// 写一帧（服务端方向，不加掩码）。
pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    opcode: u8,
    data: &[u8],
) -> io::Result<()> {
    let mut head = Vec::with_capacity(10);
    head.push(0x80 | opcode); // FIN + opcode
    let n = data.len();
    if n < 126 {
        head.push(n as u8);
    } else if n < (1 << 16) {
        head.push(126);
        head.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        head.push(127);
        head.extend_from_slice(&(n as u64).to_be_bytes());
    }
    w.write_all(&head).await?;
    w.write_all(data).await?;
    w.flush().await
}

/// 纯 Rust 的 SHA-1（FIPS 180-4），只用于 WebSocket 握手。
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let ml = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&ml.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}
