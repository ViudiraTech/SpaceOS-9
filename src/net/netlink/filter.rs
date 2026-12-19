//! Classic socket BPF subset for netlink packet selection. Unsupported
//! instructions are rejected at attach time. All branches must go forward.
use crate::{user::uaccess, vfs::VfsError};
use alloc::vec::Vec;

pub(super) struct Filter(Vec<[u8; 8]>);

impl Filter {
    pub(super) fn load(header: &[u8]) -> Result<Self, VfsError> {
        if header.len() != 16 {
            return Err(VfsError::InvalidArgument);
        }
        let n = u16::from_ne_bytes(header[..2].try_into().unwrap()) as usize;
        if !(1..=4096).contains(&n) {
            return Err(VfsError::InvalidArgument);
        }
        let ptr = u64::from_ne_bytes(header[8..].try_into().unwrap());
        let data = uaccess::read_vec(ptr, n * 8, 4096 * 8)?;
        let mut code = Vec::with_capacity(n);
        for (i, op) in data.chunks_exact(8).enumerate() {
            match u16::from_ne_bytes([op[0], op[1]]) {
                0x06 | 0x16 => (),
                0x20 | 0x28 | 0x30 | 0x54 | 0x00 | 0x80 if i + 1 < n => (),
                0x15 | 0x25 | 0x35 | 0x45 if i + 1 + usize::from(op[2].max(op[3])) < n => (),
                _ => return Err(VfsError::InvalidArgument),
            }
            code.push(op.try_into().unwrap());
        }
        Ok(Self(code))
    }
    pub(super) fn snaplen(&self, packet: &[u8]) -> usize {
        let mut a = 0u32;
        let mut pc = 0;
        while let Some(op) = self.0.get(pc) {
            let k = u32::from_ne_bytes(op[4..].try_into().unwrap());
            pc += 1;
            match op[0] {
                0x06 => return k as usize,
                0x16 => return a as usize,
                0x00 => a = k,
                0x80 => a = packet.len() as u32,
                0x54 => a &= k,
                0x20 | 0x28 | 0x30 => {
                    let width = 4 >> ((op[0] - 0x20) / 8);
                    let Some(bytes) = packet.get(k as usize..k as usize + width) else {
                        return 0;
                    };
                    a = bytes.iter().fold(0, |n, b| n << 8 | u32::from(*b));
                }
                _ => {
                    let yes = match op[0] {
                        0x15 => a == k,
                        0x25 => a > k,
                        0x35 => a >= k,
                        _ => a & k != 0,
                    };
                    pc += usize::from(if yes { op[2] } else { op[3] });
                }
            }
        }
        0
    }
}
