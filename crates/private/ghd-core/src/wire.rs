//! Framing on a broker v2 backend connection: one length-prefixed protobuf
//! [`Call`] per connection, answered by one [`Reply`].
//!
//! A frame is a little-endian `u32` byte count followed by that many bytes of
//! an encoded message. The connection is an owner-private local socket, so
//! there is no bearer token: only this user's processes can dial it.

use crate::proto::{Call, Reply};
use prost::Message;
use std::io::{self, Read, Write};

/// Largest frame either side accepts (a GraphQL answer can be large).
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

pub fn write_frame(out: &mut impl Write, message: &impl Message) -> io::Result<()> {
    let body = message.encode_to_vec();
    let len = u32::try_from(body.len())
        .ok()
        .filter(|&n| n as usize <= MAX_FRAME)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(&body)?;
    out.flush()
}

pub fn read_frame<M: Message + Default>(input: &mut impl Read) -> io::Result<M> {
    let mut len = [0_u8; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0_u8; len];
    input.read_exact(&mut body)?;
    M::decode(body.as_slice()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Send one call on `conn` and read its reply: `(status, body)`.
pub fn exchange(
    conn: &mut (impl Read + Write),
    method: &str,
    path: &str,
    body: &[u8],
) -> io::Result<(u16, Vec<u8>)> {
    write_frame(
        conn,
        &Call {
            method: method.into(),
            path: path.into(),
            body: body.to_vec(),
        },
    )?;
    let reply: Reply = read_frame(conn)?;
    let status = u16::try_from(reply.status)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad reply status"))?;
    Ok((status, reply.body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_round_trips() {
        let mut buf = Vec::new();
        let call = Call {
            method: "POST".into(),
            path: "/v1/pr/view".into(),
            body: vec![1, 2, 3],
        };
        write_frame(&mut buf, &call).expect("write");
        assert_eq!(&buf[..4], &(buf.len() as u32 - 4).to_le_bytes());
        let back: Call = read_frame(&mut buf.as_slice()).expect("read");
        assert_eq!(back, call);
    }

    #[test]
    fn an_oversized_length_is_rejected_before_allocating() {
        let header = (MAX_FRAME as u32 + 1).to_le_bytes();
        let err = read_frame::<Reply>(&mut header.as_slice()).expect_err("too large");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_truncated_frame_is_an_error() {
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &Reply {
                status: 200,
                body: vec![9; 8],
            },
        )
        .expect("write");
        buf.truncate(buf.len() - 1);
        assert!(read_frame::<Reply>(&mut buf.as_slice()).is_err());
    }
}
