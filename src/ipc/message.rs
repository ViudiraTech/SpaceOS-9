/*
 *
 *       src/ipc/message.rs
 *       Moving messages between sockets and user memory
 *
 *       2026/12/26 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Linux `sock_sendmsg()` and `sock_recvmsg()` for every way to reach them:
//! `read`, `write`, their vectored forms, and the `send` and `recv` families.
//! A datagram socket takes or gives one message per call however the buffer is
//! split. A stream has no boundaries, so it is served a piece at a time and the
//! kernel never holds more than that piece.

use alloc::vec::Vec;

use crate::{user::uaccess::IoBuffer, vfs::VfsError};

pub const MSG_PEEK: u64 = 2;
pub const MSG_WAITALL: u64 = 0x100;
pub const MSG_NOSIGNAL: u64 = 0x4000;

/// Most of a stream that is copied at a time.
const PIECE: usize = 256 * 1024;

/// How much one call of a socket's `send` may be given.
#[derive(Clone, Copy)]
pub enum Boundary {
    /// None: the bytes may be split anywhere.
    Stream,
    /// One message, of at most this many bytes.
    Message(usize),
}

/// Send `length` bytes of `from`. `send` gets the piece and whether it is the
/// first one, which carries the control data.
pub fn send(
    boundary: Boundary,
    from: &IoBuffer<'_>,
    length: usize,
    flags: u64,
    mut send: impl FnMut(&[u8], bool) -> Result<usize, VfsError>,
) -> Result<usize, VfsError> {
    let piece = match boundary {
        Boundary::Stream => length.min(PIECE),
        Boundary::Message(limit) if length > limit => return Err(VfsError::MessageTooLong),
        Boundary::Message(_) => length,
    };
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(piece)
        .map_err(|_| VfsError::NoBuffers)?;
    let mut total = 0;
    loop {
        let want = piece.min(length - total);
        buffer.clear();
        // SAFETY: `want` bytes are reserved, and only those that arrived count.
        let ready = unsafe {
            let ready = from.copy_from(total, buffer.as_mut_ptr(), want);
            buffer.set_len(ready);
            ready
        };
        let result = if ready == want || matches!(boundary, Boundary::Stream) && ready > 0 {
            send(&buffer, total == 0)
        } else {
            Err(VfsError::Fault)
        };
        match result {
            Ok(sent) => {
                total += sent;
                if total >= length || sent == 0 || matches!(boundary, Boundary::Message(_)) {
                    return Ok(total);
                }
            }
            Err(_) if total > 0 => return Ok(total),
            Err(error) => {
                if error == VfsError::BrokenPipe
                    && matches!(boundary, Boundary::Stream)
                    && flags & MSG_NOSIGNAL == 0
                {
                    crate::signal::raise_sigpipe();
                }
                return Err(error);
            }
        }
    }
}

/// How much of `capacity` to ask a socket for at a time.
pub fn portion(stream: bool, capacity: usize) -> usize {
    if stream {
        capacity.min(PIECE)
    } else {
        capacity
    }
}

/// Store `bytes` at `offset` of `to`.
pub fn store(to: &IoBuffer<'_>, offset: usize, bytes: &[u8]) -> Result<(), VfsError> {
    if to.copy_to(offset, bytes) == bytes.len() {
        Ok(())
    } else {
        Err(VfsError::Fault)
    }
}

/// `MSG_WAITALL` on a stream: after the first `done` bytes, go on until `to` is
/// full. The end of the stream, an error or a signal ends it early, and so does
/// `next` with `None`. Returns how many bytes there are.
pub fn wait_all(
    to: &IoBuffer<'_>,
    mut done: usize,
    capacity: usize,
    flags: u64,
    mut next: impl FnMut(usize) -> Result<Option<Vec<u8>>, VfsError>,
) -> usize {
    if flags & MSG_WAITALL == 0 || flags & MSG_PEEK != 0 || done == 0 {
        return done;
    }
    while done < capacity {
        let Ok(Some(bytes)) = next(portion(true, capacity - done)) else {
            break;
        };
        if bytes.is_empty() || store(to, done, &bytes).is_err() {
            break;
        }
        done += bytes.len();
    }
    done
}
